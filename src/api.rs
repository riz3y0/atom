use crate::Res;
use crate::config::{Auth, Config, antigravity_headers, chatgpt_token, claude_token, google_project, google_token, invalidate_chatgpt_token, invalidate_claude_token, invalidate_google_token, now_ms, url_host};
use serde_json::{Value, json};
use std::io::{BufRead, BufReader};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, OnceLock, mpsc};
use std::time::{Duration, Instant};

pub const INTERRUPTED: &str = "interrupted";
const THREADS_BETA: &str = "message-threads-2026-08-12";
/// Antigravity request ids only need to be unique per stream.
static GOOGLE_SEQ: AtomicU64 = AtomicU64::new(0);

/// Streaming progress, forwarded to the agent.
pub enum Delta {
    TextStart,
    Text(String),
    Thinking,
    /// Reasoning text as it streams (thinking summaries, reasoning_content).
    ThinkingText(String),
    Tool(String),
    /// This many bytes of a tool's arguments arrived.
    Args(usize),
    /// A tool_use block finished streaming (input parsed); it can start now.
    ToolReady(Value),
    /// About the request itself: a retry, or a silent server. Empty once data flows again.
    Status(String),
    /// A keep-alive: the server is still working on the reply.
    Beat,
    /// The finish reason: only usage and the end marker can follow.
    Ending,
}

#[derive(Default, Clone, Copy, Debug)]
pub struct Usage {
    pub input: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    pub output: u64,
    pub reasoning: u64,
    pub cost: Option<f64>,
}

impl Usage {
    pub fn prompt(&self) -> u64 {
        self.input + self.cache_read + self.cache_write
    }
}

fn is_model_tag(s: &str) -> bool {
    let low = s.to_ascii_lowercase();
    if matches!(low.as_str(), "free" | "beta" | "thinking" | "extended" | "latest" | "nitro" | "floor" | "exacto" | "online") {
        return true;
    }
    let bytes = low.as_bytes();
    bytes.first().is_some_and(u8::is_ascii_digit) && low.contains('b')
}

/// `model` without its `provider:` and `org/` prefixes.
pub(crate) fn strip_provider(model: &str) -> &str {
    let s = match model.split_once(':') {
        Some((left, right))
            if !left.is_empty()
                && !right.is_empty()
                && !left.contains('/')
                && (right.contains('/') || (!is_model_tag(right) && (right.contains('-') || !left.bytes().any(|b| b.is_ascii_digit() || b == b'-')))) =>
        {
            right
        }
        _ => model,
    };
    s.rsplit_once('/').map_or(s, |(_, r)| r)
}

/// Strip `provider:` and `org/` prefixes and `:tag` suffixes, lowercased.
fn norm_model(model: &str) -> String {
    let s = strip_provider(model);
    s.split_once(':').map_or(s, |(l, _)| l).to_ascii_lowercase()
}

fn is_o_series(m: &str, prefix: &str) -> bool {
    m == prefix || m.starts_with(&format!("{prefix}-")) || m.starts_with(&format!("{prefix}."))
}

/// Context window when `/models` omits it: from the model table, else by family.
pub fn known_ctx(model: &str) -> Option<u64> {
    if let Some(f) = crate::models::facts(model) {
        return Some(f.window);
    }
    let m = norm_model(model);
    if m.contains("claude") || m.starts_with("opus-") || m.starts_with("sonnet-") || m.starts_with("haiku-") {
        if m.contains("[1m]")
            || m.contains("opus-4-6")
            || m.contains("opus-4.6")
            || m.contains("sonnet-4-6")
            || m.contains("sonnet-4.6")
            || m.contains("opus-5")
            || m.contains("sonnet-5")
            || m.contains("fable")
            || m.contains("mythos")
        {
            return Some(1_000_000);
        }
        return Some(200_000);
    }
    if m.starts_with("gpt-5") {
        return Some(400_000);
    }
    if m.starts_with("gpt-4.1") || m.starts_with("gpt-4-1") {
        return Some(1_000_000);
    }
    if m.starts_with("gpt-4o") || m.starts_with("gpt-4-turbo") {
        return Some(128_000);
    }
    if is_o_series(&m, "o1") || is_o_series(&m, "o3") || is_o_series(&m, "o4") {
        return Some(200_000);
    }
    if m.starts_with("gemini-2.5")
        || m.starts_with("gemini-2.0")
        || m.starts_with("gemini-3")
        || m.starts_with("gemini-4")
        || m.starts_with("gemini-1.5")
    {
        return Some(1_000_000);
    }
    if m.contains("deepseek") {
        return Some(128_000);
    }
    if m.starts_with("grok-4") {
        return Some(256_000);
    }
    if m.starts_with("grok-3") || m.starts_with("grok-2") || m.starts_with("grok-code") {
        return Some(131_072);
    }
    if m.starts_with("qwen3") || m.starts_with("qwen-3") || m.starts_with("qwen2.5") || m.starts_with("qwen-2.5") || m.starts_with("qwq") {
        return Some(128_000);
    }
    if m.contains("kimi-k2.5") || m.contains("kimi-k2-0905") || m.contains("kimi-k2-thinking") {
        return Some(256_000);
    }
    if m.contains("kimi") || m.contains("moonshot") {
        return Some(128_000);
    }
    if m.starts_with("glm-4") || m.starts_with("glm-5") {
        return Some(128_000);
    }
    if m.contains("mistral") || m.contains("codestral") || m.contains("devstral") || m.contains("pixtral") || m.contains("ministral") {
        return Some(128_000);
    }
    if m.contains("llama-4") {
        return Some(1_000_000);
    }
    if m.contains("llama") || m.contains("gpt-oss") || m.contains("gemma") || m.contains("mixtral") {
        return Some(131_072);
    }
    None
}

/// Max output tokens: from the model table, else by family.
#[allow(dead_code)]
pub fn known_max_output(model: &str) -> Option<u64> {
    if let Some(f) = crate::models::facts(model) {
        return Some(f.max_output);
    }
    let m = norm_model(model);
    if m.contains("claude") || m.starts_with("opus-") || m.starts_with("sonnet-") || m.starts_with("haiku-") {
        if m.contains("3-5") || m.contains("3.5") {
            return Some(8_192);
        }
        if m.contains("claude-3-") && !m.contains("3-7") && !m.contains("3.7") {
            return Some(4_096);
        }
        if m.contains("opus-4-6")
            || m.contains("opus-4.6")
            || m.contains("sonnet-4-6")
            || m.contains("sonnet-4.6")
            || m.contains("opus-5")
            || m.contains("sonnet-5")
            || m.contains("haiku-5")
            || m.contains("fable")
            || m.contains("mythos")
            || m.contains("3-7")
            || m.contains("3.7")
            || m.contains("sonnet-4")
            || m.contains("haiku-4")
        {
            return Some(64_000);
        }
        if m.contains("opus-4") {
            return Some(32_000);
        }
        return Some(32_000);
    }
    if m.starts_with("gpt-5") {
        return Some(128_000);
    }
    if m.starts_with("gpt-4.1") || m.starts_with("gpt-4-1") {
        return Some(32_768);
    }
    if m.starts_with("gpt-4o") {
        return Some(16_384);
    }
    if is_o_series(&m, "o1") || is_o_series(&m, "o3") || is_o_series(&m, "o4") {
        return Some(100_000);
    }
    if m.starts_with("gemini-2.5") || m.starts_with("gemini-3") || m.starts_with("gemini-4") {
        return Some(65_536);
    }
    if m.contains("deepseek-r1") || m.contains("deepseek-reasoner") {
        return Some(64_000);
    }
    if m.contains("deepseek") {
        return Some(8_192);
    }
    if m.starts_with("grok-4") || m.starts_with("grok-3") {
        return Some(32_768);
    }
    if m.starts_with("qwen3") || m.starts_with("qwen-3") || m.contains("kimi-k2") || m.contains("mistral") || m.contains("codestral") || m.contains("devstral") {
        return Some(32_768);
    }
    None
}

/// Per-1M token pricing `(input, cache_read, cache_write, output)` in USD:
/// from the model table, else by family.
fn model_rates(model: &str) -> Option<(f64, f64, f64, f64)> {
    if let Some(rates) = crate::models::facts(model).and_then(|f| f.rates) {
        return Some(rates);
    }
    let m = &*norm_model(model);
    // Claude
    if m.contains("claude") || m.starts_with("opus-") || m.starts_with("sonnet-") || m.starts_with("haiku-") {
        if m.contains("opus-4-5")
            || m.contains("opus-4.5")
            || m.contains("opus-4-6")
            || m.contains("opus-4.6")
            || m.contains("opus-5")
            || m.contains("mythos")
        {
            return Some((5.0, 0.50, 6.25, 25.0));
        }
        if m.contains("opus") {
            return Some((15.0, 1.50, 18.75, 75.0));
        }
        if m.contains("haiku-4") || m.contains("haiku-5") {
            return Some((1.0, 0.10, 1.25, 5.0));
        }
        if m.contains("haiku-3-5") || m.contains("haiku-3.5") {
            return Some((0.80, 0.08, 1.0, 4.0));
        }
        if m.contains("haiku") {
            return Some((0.25, 0.03, 0.30, 1.25));
        }
        return Some((3.0, 0.30, 3.75, 15.0));
    }
    // OpenAI
    if m.starts_with("gpt-5-nano") {
        return Some((0.05, 0.005, 0.05, 0.40));
    }
    if m.starts_with("gpt-5-mini") {
        return Some((0.25, 0.025, 0.25, 2.00));
    }
    if m.starts_with("gpt-5-pro") {
        return Some((15.0, 1.50, 15.0, 120.0));
    }
    if m.starts_with("gpt-5") {
        return Some((1.25, 0.125, 1.25, 10.0));
    }
    if m.starts_with("gpt-4.1-nano") || m.starts_with("gpt-4-1-nano") {
        return Some((0.10, 0.025, 0.10, 0.40));
    }
    if m.starts_with("gpt-4.1-mini") || m.starts_with("gpt-4-1-mini") {
        return Some((0.40, 0.10, 0.40, 1.60));
    }
    if m.starts_with("gpt-4.1") || m.starts_with("gpt-4-1") {
        return Some((2.0, 0.50, 2.0, 8.0));
    }
    if m.starts_with("gpt-4o-mini") {
        return Some((0.15, 0.075, 0.15, 0.60));
    }
    if m.starts_with("gpt-4o") {
        return Some((2.50, 1.25, 2.50, 10.0));
    }
    if m.starts_with("o3-pro") || m.starts_with("o1-pro") {
        return Some((20.0, 5.0, 20.0, 80.0));
    }
    if m.starts_with("o3-mini") || m.starts_with("o4-mini") || m.starts_with("o1-mini") {
        return Some((1.10, 0.275, 1.10, 4.40));
    }
    if is_o_series(m, "o3") {
        return Some((2.0, 0.50, 2.0, 8.0));
    }
    if is_o_series(m, "o1") {
        return Some((15.0, 7.50, 15.0, 60.0));
    }
    // Gemini
    if m.starts_with("gemini-") && m.contains("flash-lite") {
        return Some((0.10, 0.025, 0.10, 0.40));
    }
    if m.starts_with("gemini-") && m.contains("flash") {
        return Some((0.30, 0.075, 0.30, 2.50));
    }
    if m.starts_with("gemini-") {
        return Some((1.25, 0.31, 1.25, 10.0));
    }
    // DeepSeek
    if m.contains("deepseek-r1") || m.contains("deepseek-reasoner") {
        return Some((0.55, 0.14, 0.55, 2.19));
    }
    if m.contains("deepseek") {
        return Some((0.27, 0.07, 0.27, 1.10));
    }
    // xAI Grok
    if m.starts_with("grok-4-fast") || m.starts_with("grok-code") {
        return Some((0.20, 0.05, 0.20, 0.50));
    }
    if m.starts_with("grok-3-mini") {
        return Some((0.30, 0.075, 0.30, 0.50));
    }
    if m.starts_with("grok-4") || m.starts_with("grok-3") {
        return Some((3.0, 0.75, 3.0, 15.0));
    }
    // Kimi / Moonshot
    if m.contains("kimi") || m.contains("moonshot") {
        return Some((0.60, 0.15, 0.60, 2.50));
    }
    // GLM
    if m.starts_with("glm-4.5-air") || m.starts_with("glm-4-flash") {
        return Some((0.20, 0.05, 0.20, 1.10));
    }
    if m.starts_with("glm-4") || m.starts_with("glm-5") {
        return Some((0.60, 0.11, 0.60, 2.20));
    }
    // Mistral
    if m.contains("mistral-small") || m.contains("ministral") {
        return Some((0.10, 0.10, 0.10, 0.30));
    }
    if m.contains("codestral") || m.contains("devstral") {
        return Some((0.30, 0.30, 0.30, 0.90));
    }
    if m.contains("mistral") {
        return Some((2.0, 2.0, 2.0, 6.0));
    }
    None
}

/// (input, cache-read, output) price per million tokens, with a generic
/// fallback so cost math always has usable ratios for an unknown model.
pub fn input_rates(model: &str) -> (f64, f64, f64) {
    model_rates(model).map(|(i, cr, _, o)| (i, cr, o)).unwrap_or((3.0, 0.30, 15.0))
}

/// Estimate request cost in USD; prefers provider-reported `u.cost` when present.
pub fn estimate_cost(model: &str, u: &Usage) -> Option<f64> {
    if let Some(c) = u.cost {
        return Some(c);
    }
    let (inp, cr, cw, out) = model_rates(model)?;
    Some(
        (u.input as f64 * inp + u.cache_read as f64 * cr + u.cache_write as f64 * cw + u.output as f64 * out)
            / 1_000_000.0,
    )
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
    http: crate::http::Client,
    token: Option<(String, u64)>,
    threads: bool,
    /// Response id to continue the thread from, and how many of our
    /// messages the thread already holds.
    prev: Option<String>,
    sent: usize,
    /// OpenAI Responses API continuation (`previous_response_id`) and how many
    /// messages that response already incorporates.
    resp_prev: Option<String>,
    resp_sent: usize,
    /// Endpoint rejected `/responses` (HTTP 404 or unsupported 400): stick to `/chat/completions`.
    responses_disabled: bool,
    /// Model name that rejected `include: ["reasoning.encrypted_content"]` in Responses API.
    no_resp_include_model: Option<String>,
    /// Per-session key that routes OpenAI requests to the same cache.
    pub cache_key: String,
    /// Model name that rejected Anthropic `thinking` display (avoid mutating `cfg.show_thinking`).
    no_thinking_model: Option<String>,
    /// OpenAI-compatible server rejected `stream_options`.
    no_stream_options: bool,
    /// The Claude model whose gateway refused explicit cache markers.
    no_cache_mark_model: Option<String>,
    no_parallel_model: Option<String>,
    /// Model name that rejected `reasoning_effort` / `reasoning`.
    no_reasoning_model: Option<String>,
    /// Model name that rejected `reasoning.summary` in Responses API.
    no_reasoning_summary_model: Option<String>,
    /// Google: the live Antigravity model list has been checked against `cfg.model`.
    google_model_checked: bool,
}

impl Api {
    pub fn new(cfg: Config) -> Self {
        let http = shared_http();
        let threads = cfg.threads && !cfg.auth.openai_wire();
        // The ChatGPT backend keeps nothing (`store: false`); a stable key
        // per conversation is what routes requests to a warm prompt cache.
        let cache_key = if cfg.auth == Auth::ChatGpt { crate::interop::uuid4() } else { String::new() };
        Api {
            cfg,
            http,
            token: None,
            threads,
            prev: None,
            sent: 0,
            resp_prev: None,
            resp_sent: 0,
            responses_disabled: false,
            no_resp_include_model: None,
            cache_key,
            no_thinking_model: None,
            no_stream_options: false,
            no_cache_mark_model: None,
            no_parallel_model: None,
            no_reasoning_model: None,
            no_reasoning_summary_model: None,
            google_model_checked: false,
        }
    }

    /// Call after anything that rewrites history or changes a thread's
    /// fixed fields (model, effort): the next request starts a new thread.
    pub fn reset_thread(&mut self) {
        self.prev = None;
        self.sent = 0;
        self.resp_prev = None;
        self.resp_sent = 0;
    }

    fn use_responses(&self) -> bool {
        if self.cfg.auth == Auth::ChatGpt {
            return true;
        }
        if self.cfg.auth != Auth::OpenAI || self.responses_disabled {
            return false;
        }
        let wire = self.cfg.wire();
        if wire.eq_ignore_ascii_case("responses") {
            return true;
        }
        if wire.eq_ignore_ascii_case("auto") {
            return url_host(&self.cfg.base_url).eq_ignore_ascii_case("api.openai.com")
                && is_responses_model(&self.cfg.model);
        }
        false
    }

    /// Whether the OpenAI Responses API (`/v1/responses`) wire adapter is active.
    #[allow(dead_code)]
    pub fn is_responses_active(&self) -> bool {
        self.use_responses()
    }

    /// Whether the wire protocol is actively continuing a server-side thread or
    /// response chain (sending deltas rather than full message history).
    #[allow(dead_code)]
    pub fn is_threaded_active(&self) -> bool {
        (self.threads && !matches!(self.cfg.auth, Auth::OpenAI | Auth::Google | Auth::ChatGpt) && self.prev.is_some())
            || (self.use_responses() && self.resp_prev.is_some())
    }

    /// Do ahead of time what a request would wait for: open the TCP+TLS connection, which stays
    /// in the pool, and get the login ready. Asks for no model output, so nothing is billed.
    pub fn warm(&mut self) {
        let url = match self.cfg.auth {
            Auth::OpenAI => format!("{}/models", self.cfg.base_url),
            Auth::Google => google_urls(&self.cfg.base_url).swap_remove(0),
            _ => self.cfg.base_url.clone(),
        };
        let http = self.http.clone();
        std::thread::scope(|s| {
            s.spawn(move || match http.head(&url).timeout(Duration::from_secs(10)).call() {
                Ok(r) | Err(crate::http::Error::Status(_, r)) => {
                    let _ = r.into_string();
                }
                Err(_) => {}
            });
            if self.cfg.auth == Auth::Google {
                // Two of these start the `agy` CLI, which takes seconds; all are remembered.
                s.spawn(crate::config::agy_models);
                s.spawn(google_project);
                let _ = google_token(&mut self.token).map(|t| antigravity_headers(&t));
            } else {
                let _ = self.headers(false);
            }
        });
    }

    /// Refresh the prompt cache without generating (`max_tokens: 0`).
    /// The breakpoint goes on the last real message; a placeholder user
    /// turn follows when the conversation ends with the assistant.
    /// Single-attempt short-timeout request so idle pings never block for 60s.
    pub fn ping(&mut self, system: &str, tools: &Value, msgs: &mut Vec<Value>) -> Res<Usage> {
        if matches!(self.cfg.auth, Auth::OpenAI | Auth::Google | Auth::ChatGpt) || msgs.is_empty() {
            return Ok(Usage::default());
        }
        let body = self.ping_body(system, tools, msgs);
        let url = anthropic_url(&self.cfg.base_url);
        for attempt in 0..2 {
            let h = self.headers(false)?;
            let mut req = self.http.post(&url).timeout(Duration::from_secs(15)).set("content-type", "application/json");
            for (k, v) in &h {
                req = req.set(k, v);
            }
            match req.send_string(&body) {
                Ok(r) => {
                    let v: Value = serde_json::from_reader(r.into_reader()).map_err(|e| e.to_string())?;
                    let mut u = Usage::default();
                    read_usage(&v["usage"], &mut u);
                    return Ok(u);
                }
                Err(crate::http::Error::Status(401, r)) if self.cfg.auth == Auth::Claude && attempt == 0 => {
                    let _ = r.into_string();
                    invalidate_claude_token(self.token.as_ref().map(|(t, _)| t.as_str()));
                    self.token = None;
                    continue;
                }
                Err(crate::http::Error::Status(code, r)) => {
                    let text = r.into_string().unwrap_or_default();
                    return Err(format!("HTTP {code}: {} ({})", api_error(&text), host(&url)));
                }
                Err(e) => return Err(e.to_string()),
            }
        }
        unreachable!()
    }

    /// List the provider's models, with context windows where reported.
    pub fn models(&mut self) -> Res<Vec<ModelInfo>> {
        self.models_within(Duration::from_secs(10))
    }

    pub fn models_within(&mut self, limit: Duration) -> Res<Vec<ModelInfo>> {
        if self.cfg.auth == Auth::Google {
            return Ok(google_models());
        }
        if self.cfg.auth == Auth::ChatGpt {
            return self.chatgpt_models(limit);
        }
        let base = self.cfg.base_url.clone();
        let url = match self.cfg.auth {
            Auth::OpenAI => format!("{base}/models"),
            Auth::Google | Auth::ChatGpt => unreachable!(),
            _ if base.ends_with("/v1") => format!("{base}/models?limit=1000"),
            _ => format!("{base}/v1/models?limit=1000"),
        };
        let mut v = Value::Null;
        for attempt in 0..2 {
            let mut req = self.http.get(&url).timeout(limit);
            for (k, val) in self.headers(false)? {
                req = req.set(k, &val);
            }
            match req.call() {
                Ok(r) => {
                    v = serde_json::from_reader(r.into_reader()).map_err(|e| e.to_string())?;
                    break;
                }
                Err(crate::http::Error::Status(401, r)) if self.cfg.auth == Auth::Claude && attempt == 0 => {
                    let _ = r.into_string();
                    invalidate_claude_token(self.token.as_ref().map(|(t, _)| t.as_str()));
                    self.token = None;
                    continue;
                }
                Err(crate::http::Error::Status(c, r)) => {
                    return Err(format!("HTTP {c}: {}", api_error(&r.into_string().unwrap_or_default())));
                }
                Err(e) => return Err(e.to_string()),
            }
        }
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
                    .or(m["top_provider"]["context_length"].as_u64())
                    .or(m["meta"]["n_ctx"].as_u64()) // llama.cpp: what it was started with
                    .or_else(|| known_ctx(id));
                Some(ModelInfo { id: id.into(), ctx })
            })
            .filter(|m| is_chat_model(&m.id))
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
        if self.cfg.auth != Auth::OpenAI || !is_local_or_lan(b) {
            return None;
        }
        let root = b.trim_end_matches('/').trim_end_matches("/v1");
        let get = |path: &str| -> Option<Value> {
            let r = self.http.get(&format!("{root}{path}")).timeout(Duration::from_secs(2)).call().ok()?;
            serde_json::from_reader(r.into_reader()).ok()
        };
        if let Some(ps) = get("/api/ps") {
            let loaded = ps["models"].as_array().into_iter().flatten().find(|m| {
                m["name"].as_str().is_some_and(|n| ollama_match(n, model))
                    || m["model"].as_str().is_some_and(|n| ollama_match(n, model))
            });
            if let Some(n) = loaded.and_then(|m| m["context_length"].as_u64()) {
                return Some(n);
            }
            let r = self.http.post(&format!("{root}/api/show")).timeout(Duration::from_secs(2));
            let v: Value = serde_json::from_reader(r.send_string(&json!({"model": model}).to_string()).ok()?.into_reader()).ok()?;
            return v["model_info"].as_object()?.iter().find(|(k, _)| k.ends_with(".context_length")).and_then(|(_, v)| v.as_u64());
        }
        if let Some(m) = get(&format!("/api/v0/models/{}", pct_encode(model))) {
            return m["loaded_context_length"].as_u64().or(m["max_context_length"].as_u64());
        }
        get("/props").and_then(|p| {
            let n_ctx = p["default_generation_settings"]["n_ctx"].as_u64().or(p["n_ctx"].as_u64())?;
            let slots = p["total_slots"].as_u64().unwrap_or(1);
            Some(if slots > 1 { n_ctx / slots } else { n_ctx })
        })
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
        if self.cfg.auth == Auth::Google {
            return self.send_google(system, tools, msgs, cancel, on);
        }
        if self.cfg.auth.openai_wire() {
            if self.use_responses() {
                if let Some(r) = self.try_send_responses(system, tools, msgs, cancel, on)? {
                    return Ok(r);
                }
            }
            if self.cfg.auth == Auth::ChatGpt {
                return Err("the ChatGPT backend rejected the Responses request".into());
            }
            return self.send_openai_chat(system, tools, msgs, cancel, on);
        }
        let n = msgs.len();
        if self.threads {
            // take(): any failure below leaves no thread, so the next request replays.
            if let Some(prev) = self.prev.take().filter(|_| self.sent < n) {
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

    // Some compatible endpoints reject the optional hint. Retry only on a
    // request validation error naming this field, before any stream output.
    fn disable_parallel_hint(&mut self, error: &str) -> bool {
        if (error.starts_with("HTTP 400") || error.starts_with("HTTP 422"))
            && error.to_ascii_lowercase().contains("parallel_tool_calls")
            && self.no_parallel_model.as_deref() != Some(self.cfg.model.as_str())
        {
            self.no_parallel_model = Some(self.cfg.model.clone());
            return true;
        }
        false
    }

    fn send_openai_chat(
        &mut self,
        system: &str,
        tools: &Value,
        msgs: &[Value],
        cancel: &Arc<AtomicBool>,
        on: &mut dyn FnMut(Delta),
    ) -> Res<Reply> {
        let h = self.headers(false)?;
        let url = format!("{}/chat/completions", self.cfg.base_url);
        let mut last_err = String::new();
        for _ in 0..5 {
            let body = self.openai_body(system, tools, msgs);
            match run_stream(&self.http, url.clone(), h.clone(), body, Protocol::OpenAiChat, cancel, on) {
                Ok(r) => return Ok(r),
                Err(e) if self.disable_parallel_hint(&e) => {
                    last_err = e;
                    continue;
                }
                Err(e) if self.marks_cache() && rejects_cache_marks(&e) => {
                    self.no_cache_mark_model = Some(self.cfg.model.clone());
                    last_err = e;
                }
                Err(e) if e.starts_with("HTTP 400") => {
                    let low = e.to_ascii_lowercase();
                    if !self.no_stream_options && (low.contains("stream_options") || low.contains("include_usage")) {
                        self.no_stream_options = true;
                        last_err = e;
                        continue;
                    }
                    if self.cfg.effort.is_some()
                        && self.no_reasoning_model.as_deref() != Some(self.cfg.model.as_str())
                        && (low.contains("reasoning_effort") || low.contains("reasoning"))
                    {
                        self.no_reasoning_model = Some(self.cfg.model.clone());
                        last_err = e;
                        continue;
                    }
                    return Err(e);
                }
                Err(e) => return Err(e),
            }
        }
        Err(last_err)
    }

    /// Try OpenAI `/v1/responses`. Returns `Ok(None)` when the endpoint does not
    /// support `/responses` (disabling it and letting `send` fall back cleanly to
    /// `/v1/chat/completions`).
    fn try_send_responses(
        &mut self,
        system: &str,
        tools: &Value,
        msgs: &[Value],
        cancel: &Arc<AtomicBool>,
        on: &mut dyn FnMut(Delta),
    ) -> Res<Option<Reply>> {
        let n = msgs.len();
        let mut h = self.headers(false)?;
        let mut refreshed = false;
        let url = format!("{}/responses", self.cfg.base_url);
        let mut prev = self
            .resp_prev
            .take()
            .filter(|_| self.resp_sent < n && !to_responses_input(&msgs[self.resp_sent..]).is_empty())
            .map(|id| (id, self.resp_sent));
        self.resp_sent = 0;
        let mut last_err = String::new();
        for _ in 0..7 {
            let (prev_id, start) = match &prev {
                Some((id, s)) => (Some(id.as_str()), *s),
                None => (None, 0),
            };
            let body = self.responses_body_with(system, tools, msgs, prev_id, start);
            match run_stream(&self.http, url.clone(), h.clone(), body, Protocol::OpenAiResponses, cancel, on) {
                Ok(mut r) => {
                    r.content.retain(|b| b["type"] != "text" || b["text"].as_str().is_some_and(|t| !t.is_empty()));
                    return Ok(Some(self.keep_response(r, n)));
                }
                Err(e) if e.starts_with("HTTP 401") && self.cfg.auth == Auth::ChatGpt && !refreshed => {
                    refreshed = true;
                    if let Some((t, _)) = self.token.take() {
                        invalidate_chatgpt_token(&t);
                    }
                    h = self.headers(false)?;
                    last_err = e;
                }
                Err(e) => {
                    if self.disable_parallel_hint(&e) {
                        last_err = e;
                        continue;
                    }
                    if prev.is_some() && is_prev_response_error(&e) {
                        prev = None;
                        last_err = e;
                        continue;
                    }
                    if responses_unsupported_error(&e) {
                        self.responses_disabled = true;
                        self.resp_prev = None;
                        self.resp_sent = 0;
                        return Ok(None);
                    }
                    if e.starts_with("HTTP 400") {
                        let low = e.to_ascii_lowercase();
                        if self.no_resp_include_model.as_deref() != Some(self.cfg.model.as_str())
                            && (low.contains("include") || low.contains("encrypted_content"))
                        {
                            self.no_resp_include_model = Some(self.cfg.model.clone());
                            last_err = e;
                            continue;
                        }
                        if self.cfg.show_thinking
                            && self.no_reasoning_summary_model.as_deref() != Some(self.cfg.model.as_str())
                            && (low.contains("summary") || low.contains("verified"))
                        {
                            self.no_reasoning_summary_model = Some(self.cfg.model.clone());
                            last_err = e;
                            continue;
                        }
                        if (self.cfg.effort.is_some() || is_responses_model(&self.cfg.model))
                            && self.no_reasoning_model.as_deref() != Some(self.cfg.model.as_str())
                            && (low.contains("reasoning") || low.contains("effort"))
                        {
                            self.no_reasoning_model = Some(self.cfg.model.clone());
                            last_err = e;
                            continue;
                        }
                    }
                    return Err(e);
                }
            }
        }
        Err(last_err)
    }

    // ---- Google Antigravity (Gemini wire format) ----

    /// The Antigravity API wraps a Gemini request: project, model and the
    /// `request` that the Gemini endpoint itself would take.
    fn google_body(&self, system: &str, tools: &Value, msgs: &[Value]) -> Res<String> {
        let project = google_project()?;
        let mut req = json!({
            "contents": to_google_contents(msgs),
            "generationConfig": self.google_config(),
        });
        if !system.trim().is_empty() {
            req["systemInstruction"] = json!({"parts": [{"text": system}]});
        }
        let decls = google_tools(tools);
        if !decls.is_empty() {
            req["tools"] = json!([{"functionDeclarations": decls}]);
        }
        Ok(json!({
            "project": project,
            "model": self.cfg.model,
            "request": req,
            "userAgent": "antigravity",
            "requestId": format!("atom-{}-{}", now_ms(), GOOGLE_SEQ.fetch_add(1, Relaxed)),
        })
        .to_string())
    }

    fn google_config(&self) -> Value {
        let mut gc = json!({});
        if self.cfg.max_tokens > 0 {
            gc["maxOutputTokens"] = self.cfg.max_tokens.into();
        }
        // Antigravity's thinking models take a budget; others infer it.
        // The API requires maxOutputTokens to stay above the budget.
        if self.cfg.show_thinking && self.cfg.model.to_ascii_lowercase().contains("thinking") && self.cfg.max_tokens > 2048 {
            let budget = (self.cfg.max_tokens / 2).clamp(1024, 32_000);
            gc["thinkingConfig"] = json!({"includeThoughts": true, "thinkingBudget": budget});
        }
        gc
    }

    fn send_google(
        &mut self,
        system: &str,
        tools: &Value,
        msgs: &[Value],
        cancel: &Arc<AtomicBool>,
        on: &mut dyn FnMut(Delta),
    ) -> Res<Reply> {
        // The CLI's own model list is authoritative: a retired id (e.g. `gemini-4-neon`)
        // is answered with 404, so fall back to the default model once and say so.
        if !self.google_model_checked {
            self.google_model_checked = true;
            let live = crate::config::agy_models();
            if !live.is_empty() && !live.iter().any(|m| m == &self.cfg.model) {
                let old = std::mem::replace(&mut self.cfg.model, crate::config::DEFAULT_GOOGLE_MODEL.to_string());
                on(Delta::Status(format!(
                    "Antigravity doesn't offer `{old}`; using `{}` (see `agy models`)",
                    self.cfg.model
                )));
            }
        }
        let body = self.google_body(system, tools, msgs)?;
        let urls = google_urls(&self.cfg.base_url);
        let mut last = String::new();
        let mut refreshed = false;
        loop {
            let tok = google_token(&mut self.token)?;
            let mut h = antigravity_headers(&tok);
            h.push(("accept", "text/event-stream".into()));
            let mut retry = false;
            for (i, base) in urls.iter().enumerate() {
                let url = format!("{base}/v1internal:streamGenerateContent?alt=sse");
                match run_stream(&self.http, url, h.clone(), body.clone(), Protocol::Google, cancel, on) {
                    Ok(r) => return Ok(r),
                    // The cached access token was revoked or expired: refresh once.
                    Err(e) if e.starts_with("HTTP 401") && !refreshed => {
                        invalidate_google_token(Some(&tok));
                        self.token = None;
                        refreshed = true;
                        retry = true;
                        last = e;
                        break;
                    }
                    // Sandbox endpoint down: fall through to the production one.
                    Err(e) if i + 1 < urls.len() && google_endpoint_down(&e) => last = e,
                    Err(e) => return Err(e),
                }
            }
            if !retry {
                return Err(if last.is_empty() { "Antigravity request failed".into() } else { last });
            }
        }
    }

    fn keep_response(&mut self, r: Reply, n: usize) -> Reply {
        let stored = self.cfg.auth != Auth::ChatGpt
            && !r.id.is_empty() && r.stop != "refusal" && r.stop != "max_tokens" && !r.content.is_empty();
        if stored {
            self.resp_prev = Some(r.id.clone());
            self.resp_sent = n + 1;
        } else {
            self.resp_prev = None;
            self.resp_sent = 0;
        }
        r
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
        let url = anthropic_url(&self.cfg.base_url);
        let thread = !matches!(mode, Mode::Plain);
        let mut refreshed = false;
        let mut r = loop {
            let body = self.anthropic_body(system, tools, msgs, &mode, mark, false);
            let h = self.headers(thread)?;
            match run_stream(&self.http, url.clone(), h, body, Protocol::Anthropic, cancel, on) {
                Ok(r) => break r,
                // Single-shot 401 refresh retry for Claude OAuth.
                Err(e) if e.starts_with("HTTP 401") && self.cfg.auth == Auth::Claude && !refreshed => {
                    refreshed = true;
                    invalidate_claude_token(self.token.as_ref().map(|(t, _)| t.as_str()));
                    self.token = None;
                    continue;
                }
                // A provider or model that rejects the thinking display: drop it for this model only.
                Err(e)
                    if e.starts_with("HTTP 400")
                        && e.to_ascii_lowercase().contains("thinking")
                        && self.cfg.show_thinking
                        && self.no_thinking_model.as_deref() != Some(self.cfg.model.as_str()) =>
                {
                    self.no_thinking_model = Some(self.cfg.model.clone());
                    continue;
                }
                Err(e) => return Err(e),
            }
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
            Auth::ChatGpt => {
                let (access, account) = chatgpt_token()?;
                h.push(("authorization", format!("Bearer {access}")));
                h.push(("chatgpt-account-id", account));
                h.push(("openai-beta", "responses=experimental".into()));
                h.push(("originator", "codex_cli_rs".into()));
                h.push(("session_id", self.cache_key.clone()));
                self.token = Some((access, 0));
            }
            _ => {}
        }
        if !self.cfg.auth.openai_wire() {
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
        let ttl = self.cfg.cache_ttl();
        let cc = cache_ctrl(ttl);
        let max = if ping { 0 } else { self.cfg.max_tokens.max(1) };
        let mut b = json!({"model": self.cfg.model, "max_tokens": max, "stream": !ping});
        if !matches!(mode, Mode::Continue(_)) {
            let mut sys = vec![];
            if self.cfg.auth == Auth::Claude {
                sys.push(json!({"type": "text", "text": "You are Claude Code, Anthropic's official CLI for Claude."}));
            }
            // Breakpoint 1: tools + system, stable for the whole session.
            sys.push(json!({"type": "text", "text": system, "cache_control": cc}));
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
        if self.cfg.show_thinking
            && self.no_thinking_model.as_deref() != Some(self.cfg.model.as_str())
            && thinks_by_default(&self.cfg.model)
        {
            b["thinking"] = json!({"type": "adaptive", "display": "summarized"});
        }
        let strip_openai_reasoning = |slice: &[Value]| -> Option<Vec<Value>> {
            let dirty = slice.iter().any(|m| {
                m["content"]
                    .as_array()
                    .is_some_and(|a| a.iter().any(is_openai_thinking))
            });
            if !dirty {
                return None;
            }
            Some(
                slice
                    .iter()
                    .map(|m| {
                        let mut m = m.clone();
                        if let Some(a) = m["content"].as_array_mut() {
                            a.retain(|blk| !is_openai_thinking(blk));
                            if a.is_empty() {
                                a.push(json!({"type": "text", "text": "(reasoning omitted)"}));
                            }
                        }
                        m
                    })
                    .collect(),
            )
        };
        match mode {
            // Rolling message breakpoints: last message (n - 1) and, when n >= 3
            // (outside ping), the previous turn (n - 3) to defeat Anthropic's
            // 20-block lookback limit on heavy tool turns.
            Mode::Plain => {
                let i = mark.unwrap_or(msgs.len().saturating_sub(1));
                let prev = (!ping && i >= 2).then(|| i - 2);
                if let Some(mut cleaned) = strip_openai_reasoning(msgs) {
                    if let Some(p) = prev {
                        mark_at(&mut cleaned, p, true, ttl);
                    }
                    mark_at(&mut cleaned, i, true, ttl);
                    splice(b, "messages", &cleaned)
                } else {
                    if let Some(p) = prev {
                        mark_at(msgs, p, true, ttl);
                    }
                    mark_at(msgs, i, true, ttl);
                    let s = splice(b, "messages", msgs);
                    mark_at(msgs, i, false, ttl);
                    if let Some(p) = prev {
                        mark_at(msgs, p, false, ttl);
                    }
                    s
                }
            }
            // Threads can't move breakpoints, so use top-level automatic caching.
            Mode::Create => {
                b["thread"] = json!({"type": "create"});
                b["cache_control"] = cache_ctrl(ttl);
                if let Some(cleaned) = strip_openai_reasoning(msgs) {
                    splice(b, "messages", &cleaned)
                } else {
                    splice(b, "messages", msgs)
                }
            }
            Mode::Continue(prev) => {
                b["thread"] = json!({"type": "continue", "previous_message_id": prev});
                b["cache_control"] = cache_ctrl(ttl);
                let tail = &msgs[self.sent.min(msgs.len())..];
                if let Some(cleaned) = strip_openai_reasoning(tail) {
                    splice(b, "messages", &cleaned)
                } else {
                    splice(b, "messages", tail)
                }
            }
        }
    }

    /// Whether to place cache breakpoints in a Chat Completions request. Claude
    /// caches only where it is told to, so every gateway serving it needs the
    /// markers, not just OpenRouter. One that rejects them is remembered.
    fn marks_cache(&self) -> bool {
        let m = self.cfg.model.to_ascii_lowercase();
        let openrouter = url_host(&self.cfg.base_url).eq_ignore_ascii_case("openrouter.ai");
        self.no_cache_mark_model.as_deref() != Some(self.cfg.model.as_str())
            && (m.contains("claude") || (openrouter && m.contains("gemini")))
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
        let h = url_host(&self.cfg.base_url);
        let m_low = self.cfg.model.to_ascii_lowercase();
        let keep_tool_reasoning = m_low.contains("kimi") || h.to_ascii_lowercase().contains("moonshot");
        let mut messages = to_openai_with_cache(system, msgs, self.marks_cache(), self.cfg.cache_ttl(), keep_tool_reasoning);
        // Cerebras rejects `reasoning_content` on assistant messages with HTTP 400.
        if h.to_ascii_lowercase().ends_with("cerebras.ai") {
            for m in &mut messages {
                if let Some(o) = m.as_object_mut() {
                    o.remove("reasoning_content");
                }
            }
        }
        let mut b = json!({
            "model": self.cfg.model,
            "stream": true,
            "messages": messages,
        });
        if !self.no_stream_options {
            b["stream_options"] = json!({"include_usage": true});
        }
        if !tools.is_empty() {
            b["tools"] = tools.into();
            if self.no_parallel_model.as_deref() != Some(self.cfg.model.as_str()) {
                b["parallel_tool_calls"] = true.into();
            }
        }
        if self.cfg.max_tokens > 0 {
            let k = if uses_max_completion_tokens(&self.cfg.base_url, &self.cfg.model) {
                "max_completion_tokens"
            } else {
                "max_tokens"
            };
            b[k] = self.cfg.max_tokens.into();
        }
        if let Some(e) = &self.cfg.effort {
            if self.no_reasoning_model.as_deref() != Some(self.cfg.model.as_str()) {
                b["reasoning_effort"] = e.as_str().into();
            }
        }
        if h.eq_ignore_ascii_case("api.openai.com") {
            if !self.cache_key.is_empty() {
                b["prompt_cache_key"] = self.cache_key.as_str().into();
            }
            if let Some(r) = self.cfg.cache_retention() {
                b["prompt_cache_retention"] = r.into();
            }
        }
        b.to_string()
    }

    #[cfg(test)]
    fn responses_body(&self, system: &str, tools: &Value, msgs: &[Value]) -> String {
        let (prev, start) = match self.resp_prev.as_deref() {
            Some(id) if self.resp_sent < msgs.len() => (Some(id), self.resp_sent),
            _ => (None, 0),
        };
        self.responses_body_with(system, tools, msgs, prev, start)
    }

    fn responses_body_with(
        &self,
        system: &str,
        tools: &Value,
        msgs: &[Value],
        prev: Option<&str>,
        start: usize,
    ) -> String {
        let tools: Vec<Value> = tools
            .as_array()
            .map(|a| {
                a.iter()
                    .map(|t| {
                        json!({
                            "type": "function",
                            "name": t["name"],
                            "description": t["description"],
                            "strict": false,
                            "parameters": t["input_schema"],
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        let slice = &msgs[start.min(msgs.len())..];
        let chatgpt = self.cfg.auth == Auth::ChatGpt;
        let mut input = to_responses_input(slice);
        if chatgpt {
            // Nothing is stored server-side, so items can't refer to ids.
            for i in &mut input {
                if let Some(o) = i.as_object_mut() {
                    o.remove("id");
                }
            }
        }
        let mut b = json!({
            "model": self.cfg.model,
            "instructions": system,
            "stream": true,
            "store": !chatgpt,
        });
        // Move the entire transcript instead of copying it through json!.
        b["input"] = Value::Array(input);
        if let Some(id) = prev {
            b["previous_response_id"] = id.into();
        }
        if self.no_resp_include_model.as_deref() != Some(self.cfg.model.as_str()) {
            b["include"] = json!(["reasoning.encrypted_content"]);
        }
        if !tools.is_empty() {
            b["tools"] = tools.into();
            if self.no_parallel_model.as_deref() != Some(self.cfg.model.as_str()) {
                b["parallel_tool_calls"] = true.into();
            }
        }
        if self.cfg.max_tokens > 0 && !chatgpt {
            b["max_output_tokens"] = self.cfg.max_tokens.into();
        }
        if self.no_reasoning_model.as_deref() != Some(self.cfg.model.as_str()) {
            let mut r = serde_json::Map::new();
            if let Some(e) = &self.cfg.effort {
                r.insert("effort".into(), map_responses_effort(e).into());
            }
            if self.cfg.show_thinking
                && self.no_reasoning_summary_model.as_deref() != Some(self.cfg.model.as_str())
                && (self.cfg.effort.is_some() || is_responses_model(&self.cfg.model))
            {
                r.insert("summary".into(), "auto".into());
            }
            if !r.is_empty() {
                b["reasoning"] = Value::Object(r);
            }
        }
        if url_host(&self.cfg.base_url).eq_ignore_ascii_case("api.openai.com") {
            if !self.cache_key.is_empty() {
                b["prompt_cache_key"] = self.cache_key.as_str().into();
            }
            if let Some(r) = self.cfg.cache_retention() {
                b["prompt_cache_retention"] = r.into();
            }
        }
        if chatgpt && !self.cache_key.is_empty() {
            b["prompt_cache_key"] = self.cache_key.as_str().into();
        }
        b.to_string()
    }
}

/// One connection pool for every Api (main agent, subagents, discovery,
/// login), so warm TLS connections get reused.
pub fn shared_http() -> crate::http::Client {
    static A: OnceLock<crate::http::Client> = OnceLock::new();
    A.get_or_init(|| {
        crate::http::Client::new(ureq::Agent::config_builder()
            .proxy(crate::http::env_proxy())
            .tls_config(crate::http::tls())
            .http_status_as_error(false)
            .timeout_connect(Some(Duration::from_secs(30)))
            // Reasoning models can stream nothing for minutes mid-response: keep reads long.
            .timeout_per_read(Some(Duration::from_secs(600)))
            // Tool runs and typing outlast ureq's 15 s default, and nearly every provider keeps
            // an idle connection for over 15 minutes. After a Wi-Fi change a pooled socket can
            // be dead without a FIN, pass the reuse probe, and swallow the request until the
            // read timeout, so keep it for long only where the kernel notices.
            .max_idle_age(Duration::from_secs(if crate::http::PROBED { 600 } else { 90 }))
            .max_idle_connections_per_host(8)
            .build())
    })
    .clone()
}

/// From the thread that reads a response to the one that waits for it.
enum Wire {
    D(Delta),
    /// The outer error is a request that never got a response, the inner one a broken stream.
    End(Res<Res<Reply>>),
}

fn is_chat_model(id: &str) -> bool {
    const SKIP: [&str; 13] = [
        "dall-e",
        "imagen",
        "flux",
        "whisper",
        "tts",
        "embed",
        "moderation",
        "realtime",
        "sora",
        "rerank",
        "babbage",
        "davinci",
        "transcribe",
    ];
    let low = id.to_ascii_lowercase();
    !SKIP.iter().any(|s| low.contains(s))
}

fn is_local_or_lan(base_url: &str) -> bool {
    let h = url_host(base_url).to_ascii_lowercase();
    if h == "localhost" || h == "[::1]" || h == "0.0.0.0" || h.ends_with(".local") || h.contains("ollama") {
        return true;
    }
    let ip_s = h.trim_start_matches('[').trim_end_matches(']');
    if let Ok(ip) = ip_s.parse::<std::net::IpAddr>() {
        return match ip {
            std::net::IpAddr::V4(v4) => {
                let o = v4.octets();
                o[0] == 127
                    || o[0] == 10
                    || (o[0] == 192 && o[1] == 168)
                    || (o[0] == 172 && (16..=31).contains(&o[1]))
                    || o[0] == 100
            }
            std::net::IpAddr::V6(v6) => v6.is_loopback() || (v6.segments()[0] & 0xfe00) == 0xfc00,
        };
    }
    false
}

fn ollama_match(a: &str, b: &str) -> bool {
    fn norm(s: &str) -> &str {
        s.strip_suffix(":latest").unwrap_or(s)
    }
    a == b || norm(a) == norm(b)
}

fn pct_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn uses_max_completion_tokens(base_url: &str, model: &str) -> bool {
    if !url_host(base_url).eq_ignore_ascii_case("api.openai.com") {
        return false;
    }
    let m = norm_model(model);
    is_o_series(&m, "o1") || is_o_series(&m, "o3") || is_o_series(&m, "o4") || m.starts_with("gpt-5")
}

/// Models on `api.openai.com` that natively benefit from `/v1/responses`
/// (encrypted reasoning continuity, `previous_response_id`, reasoning summaries).
fn is_responses_model(model: &str) -> bool {
    let m = norm_model(model);
    m.starts_with("gpt-5") || is_o_series(&m, "o3") || is_o_series(&m, "o4") || m.contains("codex")
}

fn map_responses_effort(e: &str) -> &'static str {
    match e.to_ascii_lowercase().as_str() {
        "none" => "none",
        "minimal" => "minimal",
        "low" => "low",
        "medium" => "medium",
        "high" | "xhigh" | "max" => "high",
        _ => "medium",
    }
}

fn is_openai_thinking(blk: &Value) -> bool {
    blk["openai_reasoning"] == true || blk.get("openai_item").is_some_and(|v| !v.is_null())
}

fn is_prev_response_error(e: &str) -> bool {
    if e.starts_with("HTTP 404") {
        let low = e.to_ascii_lowercase();
        if low.contains("model") && (low.contains("does not exist") || low.contains("not found")) && !low.contains("previous") {
            return false;
        }
        return true;
    }
    if !e.starts_with("HTTP 400") {
        return false;
    }
    let low = e.to_ascii_lowercase();
    low.contains("previous_response")
        || low.contains("previous response")
        || (!low.contains("responses")
            && low.contains("response")
            && (low.contains("not found") || low.contains("expired") || low.contains("invalid") || low.contains("does not exist")))
}

fn responses_unsupported_error(e: &str) -> bool {
    if e.starts_with("HTTP 404") {
        let low = e.to_ascii_lowercase();
        // A typo / unavailable model name on api.openai.com should not disable `/responses`.
        if low.contains("model") && (low.contains("does not exist") || low.contains("not found")) && !low.contains("responses") {
            return false;
        }
        return true;
    }
    if e.starts_with("HTTP 405") {
        return true;
    }
    if !e.starts_with("HTTP 400") {
        return false;
    }
    let low = e.to_ascii_lowercase();
    if low.contains("context_length") || low.contains("maximum context") || low.contains("too many tokens") {
        return false;
    }
    low.contains("chat/completions")
        || low.contains("not implemented")
        || low.contains("unsupported endpoint")
        || low.contains("unknown endpoint")
        || low.contains("invalid endpoint")
        || low.contains("unknown path")
        || low.contains("invalid path")
        || (low.contains("responses")
            && (low.contains("not supported")
                || low.contains("unsupported")
                || low.contains("not available")
                || low.contains("not found")
                || low.contains("unknown")
                || low.contains("disabled")
                || low.contains("does not exist")))
}

fn cache_ctrl(ttl: Option<&str>) -> Value {
    match ttl {
        Some("1h") => json!({"type": "ephemeral", "ttl": "1h"}),
        _ => json!({"type": "ephemeral"}),
    }
}

fn jitter_ms(cap_ms: u64) -> u64 {
    static SEQ: AtomicU64 = AtomicU64::new(1);
    let n = SEQ.fetch_add(1, Relaxed);
    let mut x = now_ms() ^ ((std::process::id() as u64) << 32) ^ n.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^= x >> 31;
    let floor = 250.min(cap_ms);
    if cap_ms <= floor { cap_ms } else { floor + (x % (cap_ms - floor + 1)) }
}

fn parse_retry_after_ms(retry_after_ms: Option<&str>, retry_after: Option<&str>) -> Option<u64> {
    if let Some(ms) = retry_after_ms.and_then(|s| s.trim().parse::<f64>().ok()).filter(|v| v.is_finite() && *v >= 0.0) {
        return Some((ms.ceil() as u64).clamp(1_000, 60_000));
    }
    if let Some(secs) = retry_after.and_then(|s| s.trim().parse::<f64>().ok()).filter(|v| v.is_finite() && *v >= 0.0) {
        return Some(((secs * 1000.0).ceil() as u64).clamp(1_000, 60_000));
    }
    None
}

fn sleep_cancelable(ms: u64, cancel: &AtomicBool) -> bool {
    let mut left = ms;
    while left > 0 {
        if cancel.load(Relaxed) {
            return true;
        }
        let step = left.min(100);
        std::thread::sleep(Duration::from_millis(step));
        left -= step;
    }
    cancel.load(Relaxed)
}

pub(crate) fn transient_stream_err(e: &str) -> bool {
    if e == INTERRUPTED {
        return false;
    }
    let l = e.to_ascii_lowercase();
    if l.starts_with("stream error:") {
        // A number in the tag is the HTTP status it would have been before the stream began.
        let status = l.rsplit_once('[').and_then(|(_, tag)| tag.split([' ', ']']).next()?.parse().ok());
        return status.is_some_and(retryable)
            || ["overloaded", "rate_limit", "api_error", "server_error", "upstream", "temporarily", "internal", "unavailable", "timeout", "timed out", "disconnected"]
                .iter()
                .any(|k| l.contains(k));
    }
    l.contains("stream ended unexpectedly")
        || l.contains("connection reset")
        || l.contains("unexpected eof")
        || l.contains("broken pipe")
        || l.contains("timed out")
        || l.contains("connection aborted")
        || l.starts_with("stream: ")
}

#[derive(Clone, Copy)]
enum Protocol {
    Anthropic,
    OpenAiChat,
    OpenAiResponses,
    /// Google Antigravity (`v1internal:streamGenerateContent` SSE).
    Google,
}

/// POST and parse a streamed reply. A stream that breaks before any text or tool
/// output is asked for again.
fn run_stream(
    http: &crate::http::Client,
    url: String,
    headers: Vec<(&'static str, String)>,
    body: String,
    proto: Protocol,
    cancel: &Arc<AtomicBool>,
    on: &mut dyn FnMut(Delta),
) -> Res<Reply> {
    let req = Arc::new((url, headers, body));
    let mut wait_ms: u64 = 1_000;
    for attempt in 0.. {
        let mut emitted = false;
        let res = stream_once(http, &req, proto, cancel, &mut |d| {
            emitted |= matches!(d, Delta::TextStart | Delta::Text(_) | Delta::Tool(_) | Delta::ToolReady(_));
            on(d);
        })?;
        match res {
            Err(e) if !emitted && attempt < 3 && transient_stream_err(&e) => {
                let delay = jitter_ms(wait_ms);
                on(Delta::Status(format!("{e} (retrying in {:.1}s)", delay as f64 / 1000.0)));
                if sleep_cancelable(delay, cancel) {
                    return Err(INTERRUPTED.into());
                }
                wait_ms = (wait_ms * 2).min(16_000);
            }
            res => return res,
        }
    }
    unreachable!()
}

/// One streamed request. A thread of its own reads the response, so an interrupt returns at
/// once even while the server is silent, and leaving closes the connection under that thread.
/// The outer error is final: `post` has already retried what can fail before a response.
fn stream_once(
    http: &crate::http::Client,
    req: &Arc<(String, Vec<(&'static str, String)>, String)>,
    proto: Protocol,
    cancel: &AtomicBool,
    on: &mut dyn FnMut(Delta),
) -> Res<Res<Reply>> {
    let link = Arc::new(crate::http::Link::default());
    let (tx, rx) = mpsc::channel();
    std::thread::spawn({
        let (http, req, link) = (http.clone(), req.clone(), link.clone());
        move || {
            link.hold();
            let (url, headers, body) = &*req;
            let mut send = |d| drop(tx.send(Wire::D(d)));
            let mut stream = None;
            let res = post(&http, url, headers, body, &link, &mut send).map(|resp| {
                let r = stream.insert(BufReader::with_capacity(16 << 10, resp.into_reader()));
                match proto {
                    Protocol::Anthropic => parse_anthropic(r, &link.gone, &mut send),
                    Protocol::OpenAiChat => parse_openai(r, &link.gone, &mut send),
                    Protocol::OpenAiResponses => parse_responses(r, &link.gone, &mut send),
                    Protocol::Google => parse_google(r, &link.gone, &mut send),
                }
            });
            let complete = matches!(res, Ok(Ok(_)));
            let _ = tx.send(Wire::End(res));
            if let Some(mut r) = stream.filter(|_| complete) {
                // Reading to the end of the body puts the connection back in the pool.
                let _ = std::io::copy(&mut r, &mut std::io::sink());
            }
            link.release();
        }
    });
    let host = host(&req.0);
    let mut told = 0; // the silence last reported, in seconds
    let mut ending = false;
    // Keep-alives so far, and the longest gap between two signs of life.
    let (mut beats, mut last, mut gap) = (0, Instant::now(), Duration::ZERO);
    let res = loop {
        let got = rx.recv_timeout(Duration::from_millis(20));
        if got.is_ok() {
            gap = gap.max(last.elapsed());
            last = Instant::now();
        }
        let quiet = link.quiet();
        let s = quiet.as_secs();
        if s >= 10 && s != told {
            told = s;
            on(Delta::Status(format!("no data from {host} for {s}s")));
        } else if s < 10 && told > 0 {
            told = 0;
            on(Delta::Status(String::new()));
        }
        match got {
            Ok(Wire::End(r)) => {
                // The body ends about now, or never does: waiting a moment usually saves the connection.
                let _ = rx.recv_timeout(Duration::from_millis(250));
                break r;
            }
            _ if cancel.load(Relaxed) => break Err(INTERRUPTED.into()),
            Ok(Wire::D(Delta::Beat)) => beats += 1,
            Ok(Wire::D(Delta::Ending)) => ending = true,
            Ok(Wire::D(d)) => on(d),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break Err("stream reader stopped".into()),
        }
        // Complete, but the server neither says so nor closes: closing it ourselves ends the reply.
        if ending && quiet > Duration::from_secs(3) {
            link.close();
        }
        // A server that kept sending keep-alives and stopped is gone, unlike one that never does.
        if beats >= 3 && quiet > Duration::from_secs(120).max(gap * 4) {
            break Ok(Err(format!("stream: no data from {host} for {s}s")));
        }
    };
    link.cut();
    res
}

/// The host a request went to, for errors: which provider said no.
fn host(url: &str) -> &str {
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    rest.split('/').next().unwrap_or(rest)
}

/// HTTP statuses that can go away by themselves.
fn retryable(status: u16) -> bool {
    matches!(status, 408 | 409 | 429 | 500..=599)
}

/// Classify a transport error into `(retryable, fast_immediate_first_retry)`.
fn classify_transport(t: &ureq::Error) -> (bool, bool) {
    let msg = t.to_string().to_ascii_lowercase();
    match t {
        ureq::Error::Http(_) | ureq::Error::BadUri(_) | ureq::Error::TooManyRedirects
        | ureq::Error::InvalidProxyUrl | ureq::Error::RequireHttpsOnly(_) | ureq::Error::RedirectFailed => (false,false),
        ureq::Error::HostNotFound => {
            let temp = msg.contains("try again") || msg.contains("temporary");
            (temp, false)
        }
        _ => {
            if [
                "certificate",
                "unknownissuer",
                "unknown issuer",
                "invalidpeer",
                "badcertificate",
                "notvalidforname",
                "cert verify",
                "self signed",
                "self-signed",
            ]
            .iter()
            .any(|k| msg.contains(k))
            {
                return (false, false);
            }
            let stale_conn = [
                "unexpected eof",
                "eof",
                "broken pipe",
                "connection reset",
                "connection aborted",
            ]
            .iter()
            .any(|k| msg.contains(k));
            (true, stale_conn)
        }
    }
}

fn post(
    http: &crate::http::Client,
    url: &str,
    headers: &[(&str, String)],
    body: &str,
    link: &crate::http::Link,
    on: &mut dyn FnMut(Delta),
) -> Res<crate::http::Response> {
    let mut cap_ms: u64 = 1_000;
    for attempt in 0.. {
        // Every model request here streams, and providers send the headers as soon as they
        // accept it (generation, reasoning included, happens in the body), so silence this
        // long means a dead connection: retry on a fresh one instead of waiting the 10-minute
        // read timeout. Generous for local servers that load the model before answering;
        // the retry finds it loaded.
        let mut req = http.post(url).headers_within(Duration::from_secs(180)).set("content-type", "application/json");
        for (k, v) in headers {
            req = req.set(k, v);
        }
        let (retry, fast_reset, msg, after_ms) = match req.send_string(body) {
            Ok(r) => return Ok(r),
            Err(crate::http::Error::Status(code, r)) => {
                let after = parse_retry_after_ms(r.header("retry-after-ms"), r.header("retry-after"));
                let text = r.into_string().unwrap_or_default();
                (
                    retryable(code),
                    false,
                    format!("HTTP {code}: {} ({})", api_error(&text), host(url)),
                    after,
                )
            }
            Err(crate::http::Error::Transport(t)) => {
                let (retryable, stale) = classify_transport(&t);
                (retryable, stale, t.to_string(), None)
            }
        };
        if !retry || attempt >= 6 {
            return Err(msg);
        }
        // Fast immediate 1st retry on stale pooled keep-alive EOF / reset.
        if fast_reset && attempt == 0 {
            if link.gone.load(Relaxed) {
                return Err(INTERRUPTED.into());
            }
            continue;
        }
        let delay_ms = after_ms.unwrap_or_else(|| jitter_ms(cap_ms.min(60_000)));
        link.rest(Duration::from_millis(delay_ms));
        on(Delta::Status(format!("{msg} (retrying in {:.1}s)", delay_ms as f64 / 1000.0)));
        if sleep_cancelable(delay_ms, &link.gone) {
            return Err(INTERRUPTED.into());
        }
        cap_ms = (cap_ms * 2).min(60_000);
    }
    unreachable!()
}

/// Models whose thinking is on even when the request omits `thinking`.
fn thinks_by_default(model: &str) -> bool {
    let m = model.to_ascii_lowercase();
    [
        "claude-opus-4-6",
        "claude-sonnet-4-6",
        "opus-4-6",
        "sonnet-4-6",
        "opus-5",
        "sonnet-5",
        "haiku-5",
        "fable",
        "mythos",
    ]
    .iter()
    .any(|k| m.contains(k))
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

fn is_cacheable(b: &Value) -> bool {
    match b["type"].as_str().unwrap_or("") {
        "thinking" | "redacted_thinking" | "" => false,
        "text" => b["text"].as_str().is_some_and(|t| !t.is_empty()),
        _ => true,
    }
}

fn mark_at(msgs: &mut [Value], i: usize, on: bool, ttl: Option<&str>) {
    let Some(m) = msgs.get_mut(i) else { return };
    if let Some(s) = m["content"].as_str().map(str::to_owned) {
        if s.is_empty() {
            return;
        }
        m["content"] = json!([{"type": "text", "text": s}]);
    }
    let Some(arr) = m["content"].as_array_mut() else { return };
    if on {
        if let Some(b) = arr.iter_mut().rev().find(|b| is_cacheable(b)).and_then(|b| b.as_object_mut()) {
            b.insert("cache_control".into(), cache_ctrl(ttl));
        }
    } else {
        for b in arr.iter_mut() {
            if let Some(o) = b.as_object_mut() {
                o.remove("cache_control");
            }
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

fn document_notice(b: &Value) -> Option<String> {
    if b["type"] != "document" {
        return None;
    }
    let kind = b["source"]["media_type"].as_str().unwrap_or("document");
    Some(match b["title"].as_str().filter(|t| !t.is_empty()) {
        Some(t) => format!("[attached document: {t} ({kind}) — not supported by this provider]"),
        None => format!("[attached document ({kind}) — not supported by this provider]"),
    })
}

#[cfg(test)]
fn to_openai(system: &str, msgs: &[Value]) -> Vec<Value> {
    to_openai_with_cache(system, msgs, false, None, false)
}

/// A gateway that can't take cache markers: it names the field, or insists on
/// plain-string message content.
fn rejects_cache_marks(error: &str) -> bool {
    let low = error.to_ascii_lowercase();
    (low.starts_with("http 400") || low.starts_with("http 422"))
        && (low.contains("cache_control") || (low.contains("content") && low.contains("string")))
}

/// Put a cache breakpoint on the end of one Chat Completions message.
fn mark_openai(m: &mut Value, cc: &Value) {
    if let Some(s) = m["content"].as_str().filter(|s| !s.is_empty()).map(str::to_owned) {
        m["content"] = json!([{"type": "text", "text": s, "cache_control": cc}]);
    } else if let Some(b) = m["content"].as_array_mut().and_then(|a| a.last_mut()).and_then(|b| b.as_object_mut()) {
        b.insert("cache_control".into(), cc.clone());
    }
}

fn to_openai_with_cache(
    system: &str,
    msgs: &[Value],
    mark_cache: bool,
    ttl: Option<&str>,
    keep_tool_reasoning: bool,
) -> Vec<Value> {
    let cc = cache_ctrl(ttl);
    let sys_msg = if mark_cache && !system.is_empty() {
        json!({"role": "system", "content": [{"type": "text", "text": system, "cache_control": cc}]})
    } else {
        json!({"role": "system", "content": system})
    };
    // Only replay `reasoning_content` for assistant messages in the active user
    // turn's tool loop (after the last real user message). Prior completed turns
    // have their reasoning stripped to save input tokens on DeepSeek/GLM, except
    // when `keep_tool_reasoning` is set (Kimi/Moonshot requires reasoning_content
    // on every assistant message that carries `tool_calls`).
    let last_real_user_idx = msgs.iter().rposition(|m| {
        if m["role"] != "user" {
            return false;
        }
        match &m["content"] {
            Value::String(s) => !s.is_empty(),
            Value::Array(bs) => {
                !bs.iter().any(|b| b["type"] == "tool_result")
                    && bs.iter().any(|b| {
                        (b["type"] == "text" && b["text"].as_str().is_some_and(|t| !t.is_empty()))
                            || image_part(b).is_some()
                            || document_notice(b).is_some()
                    })
            }
            _ => false,
        }
    });
    let mut out = vec![sys_msg];
    for (idx, m) in msgs.iter().enumerate() {
        let bs = blocks(m);
        let text: Vec<String> = bs
            .iter()
            .filter_map(|b| match b["type"].as_str()? {
                "text" => b["text"].as_str().map(String::from),
                "document" => document_notice(b),
                _ => None,
            })
            .collect();
        let text = text.join("\n");
        if m["role"] == "assistant" {
            let calls: Vec<Value> = bs
                .iter()
                .filter(|b| b["type"] == "tool_use")
                .map(|b| json!({"id": b["id"], "type": "function", "function": {"name": b["name"], "arguments": b["input"].to_string()}}))
                .collect();
            let mut o = json!({"role": "assistant", "content": if text.is_empty() { Value::Null } else { text.into() }});
            let in_active_turn = last_real_user_idx.map_or(true, |u| idx > u);
            let must_keep = keep_tool_reasoning && !calls.is_empty();
            if in_active_turn || must_keep {
                let reasoning: Vec<&str> = bs
                    .iter()
                    .filter(|b| b["type"] == "thinking" && b["openai_reasoning"] == true)
                    .filter_map(|b| b["thinking"].as_str())
                    .filter(|s| !s.is_empty())
                    .collect();
                if !reasoning.is_empty() {
                    o["reasoning_content"] = reasoning.join("\n").into();
                } else if must_keep {
                    o["reasoning_content"] = " ".into();
                }
            }
            if !calls.is_empty() {
                o["tool_calls"] = calls.into();
            }
            out.push(o);
        } else {
            // Tool messages are text-only here: images they carried follow as a user message.
            let mut parts: Vec<Value> = vec![];
            for b in bs.iter().filter(|b| b["type"] == "tool_result") {
                let mut rt = result_text(&b["content"]);
                for doc in b["content"].as_array().into_iter().flatten().filter_map(document_notice) {
                    if !rt.is_empty() {
                        rt.push('\n');
                    }
                    rt.push_str(&doc);
                }
                out.push(json!({"role": "tool", "tool_call_id": b["tool_use_id"], "content": rt}));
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
    if mark_cache {
        // The newest message, so the next request reads back everything up to
        // it, and the end of the previous round, which this request reads back:
        // Claude looks back only 20 blocks, less than one busy round of tools.
        let input = |m: &Value| matches!(m["role"].as_str(), Some("user" | "tool"));
        let last = out.iter().rposition(input);
        let prev = last
            .and_then(|i| out[..i].iter().rposition(|m| m["role"] == "assistant"))
            .and_then(|i| out[..i].iter().rposition(input));
        for i in [last, prev].into_iter().flatten() {
            mark_openai(&mut out[i], &cc);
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

fn responses_image_part(b: &Value) -> Option<Value> {
    if b["type"] != "image" {
        return None;
    }
    let s = &b["source"];
    let url = format!("data:{};base64,{}", s["media_type"].as_str()?, s["data"].as_str()?);
    Some(json!({"type": "input_image", "image_url": url}))
}

/// Convert canonical Anthropic-style messages into OpenAI `/v1/responses` input items.
fn to_responses_input(msgs: &[Value]) -> Vec<Value> {
    let mut out = vec![];
    for m in msgs {
        let bs = blocks(m);
        if m["role"] == "assistant" {
            let mut text_parts: Vec<Value> = vec![];
            let flush_text = |parts: &mut Vec<Value>, out: &mut Vec<Value>| {
                if !parts.is_empty() {
                    out.push(json!({"type": "message", "role": "assistant", "content": std::mem::take(parts)}));
                }
            };
            for b in &bs {
                match b["type"].as_str().unwrap_or("") {
                    "thinking" => {
                        if b.get("openai_item").is_some_and(Value::is_object) {
                            flush_text(&mut text_parts, &mut out);
                            out.push(b["openai_item"].clone());
                        }
                    }
                    "text" => {
                        if let Some(t) = b["text"].as_str().filter(|s| !s.is_empty()) {
                            text_parts.push(json!({"type": "output_text", "text": t}));
                        }
                    }
                    "document" => {
                        if let Some(notice) = document_notice(b) {
                            text_parts.push(json!({"type": "output_text", "text": notice}));
                        }
                    }
                    "tool_use" => {
                        flush_text(&mut text_parts, &mut out);
                        let args = if b["input"].is_null() { "{}".into() } else { b["input"].to_string() };
                        out.push(json!({
                            "type": "function_call",
                            "call_id": b["id"],
                            "name": b["name"],
                            "arguments": args,
                        }));
                    }
                    _ => {}
                }
            }
            flush_text(&mut text_parts, &mut out);
        } else {
            let mut parts: Vec<Value> = vec![];
            for b in bs.iter().filter(|b| b["type"] == "tool_result") {
                let mut rt = result_text(&b["content"]);
                for doc in b["content"].as_array().into_iter().flatten().filter_map(document_notice) {
                    if !rt.is_empty() {
                        rt.push('\n');
                    }
                    rt.push_str(&doc);
                }
                out.push(json!({
                    "type": "function_call_output",
                    "call_id": b["tool_use_id"],
                    "output": rt,
                }));
                parts.extend(b["content"].as_array().into_iter().flatten().filter_map(responses_image_part));
            }
            for b in &bs {
                match b["type"].as_str().unwrap_or("") {
                    "text" => {
                        if let Some(t) = b["text"].as_str().filter(|s| !s.is_empty()) {
                            parts.push(json!({"type": "input_text", "text": t}));
                        }
                    }
                    "document" => {
                        if let Some(notice) = document_notice(b) {
                            parts.push(json!({"type": "input_text", "text": notice}));
                        }
                    }
                    "image" => {
                        if let Some(img) = responses_image_part(b) {
                            parts.push(img);
                        }
                    }
                    _ => {}
                }
            }
            if !parts.is_empty() {
                out.push(json!({"type": "message", "role": "user", "content": parts}));
            }
        }
    }
    out
}

fn sse_data(line: &str) -> Option<&str> {
    line.strip_prefix("data:").map(str::trim)
}

/// Read a stream's next line into `line`; false at its end. Once the finish reason is in
/// (`ended`), a broken connection is an end too: only usage and the end marker can be missing.
fn next_line(r: &mut impl BufRead, line: &mut String, ended: bool, cancel: &AtomicBool, on: &mut dyn FnMut(Delta)) -> Res<bool> {
    line.clear();
    let n = match r.read_line(line) {
        Ok(n) => n,
        Err(_) if ended => 0,
        Err(e) => return Err(format!("stream: {e}")),
    };
    if cancel.load(Relaxed) {
        return Err(INTERRUPTED.into());
    }
    if line.starts_with(':') {
        on(Delta::Beat);
    }
    Ok(n > 0)
}

/// A provider's error event in one line: its message, tagged with what names the error.
fn sse_error(v: &Value, raw: &str) -> String {
    let err = [&v["response"]["error"], &v["error"]].into_iter().find(|e| e.is_object()).unwrap_or(v);
    let msg = err["message"].as_str().or(v["error"].as_str()).unwrap_or(raw);
    let name = ["code", "status", "type"].iter().find_map(|k| err[*k].as_str().filter(|c| !c.is_empty() && *c != "error"));
    let status = err["code"].as_u64().map(|c| c.to_string());
    let tag: Vec<&str> = status.as_deref().into_iter().chain(name).collect();
    if tag.is_empty() { format!("stream error: {msg}") } else { format!("stream error: {msg} [{}]", tag.join(" ")) }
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

fn parse_anthropic(mut r: impl BufRead, cancel: &AtomicBool, on: &mut dyn FnMut(Delta)) -> Res<Reply> {
    let (mut content, mut bufs): (Vec<Value>, Vec<String>) = (vec![], vec![]);
    let mut finished = Vec::new();
    let mut next_ready = 0;
    let (mut usage, mut stop, mut id, mut model, mut stopped) = (Usage::default(), String::new(), String::new(), String::new(), false);
    let mut line = String::new();
    while next_line(&mut r, &mut line, !stop.is_empty(), cancel, on)? {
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
            "content_block_start" if i < 1024 => {
                let b = v["content_block"].clone();
                match b["type"].as_str().unwrap_or("") {
                    "text" => on(Delta::TextStart),
                    "thinking" | "redacted_thinking" => on(Delta::Thinking),
                    "tool_use" => on(Delta::Tool(b["name"].as_str().unwrap_or("").into())),
                    _ => {}
                }
                if content.len() <= i {
                    content.resize(i + 1, Value::Null);
                    bufs.resize(i + 1, String::new());
                    finished.resize(i + 1, false);
                }
                content[i] = b;
                bufs[i].clear();
            }
            "content_block_delta" if i < content.len() && !content[i].is_null() => {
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
                    "input_json_delta" => {
                        bufs[i].push_str(s("partial_json"));
                        on(Delta::Args(s("partial_json").len()));
                    }
                    _ => {}
                }
            }
            "content_block_stop" if i < content.len() && !content[i].is_null() => {
                if content[i]["type"] == "tool_use" {
                    if !bufs[i].is_empty() || content[i]["input"].is_null() {
                        content[i]["input"] = parse_input(&bufs[i]);
                    }
                }
                finished[i] = true;
                while finished.get(next_ready) == Some(&true) {
                    if content[next_ready]["type"] == "tool_use" {
                        on(Delta::ToolReady(content[next_ready].clone()));
                    }
                    next_ready += 1;
                }
            }
            "message_delta" => {
                if let Some(s) = v["delta"]["stop_reason"].as_str() {
                    stop = s.into();
                    on(Delta::Ending);
                }
                read_usage(&v["usage"], &mut usage);
            }
            "message_stop" => {
                stopped = true;
                break;
            }
            "ping" => on(Delta::Beat),
            "error" => return Err(sse_error(&v, d)),
            _ => {}
        }
    }
    if !stopped && stop.is_empty() {
        return Err("stream ended unexpectedly (truncated SSE)".into());
    }
    for (i,b) in content.iter_mut().enumerate() {
        if b["type"] == "tool_use" && !finished[i] {
            b["input"] = json!({"_invalid_json":"incomplete tool call"});
        }
    }
    content.retain(|b| !b.is_null());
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
    } else if u["cache_creation"].is_object() {
        let m5 = u["cache_creation"]["ephemeral_5m_input_tokens"].as_u64().unwrap_or(0);
        let h1 = u["cache_creation"]["ephemeral_1h_input_tokens"].as_u64().unwrap_or(0);
        if m5 + h1 > 0 {
            out.cache_write = m5 + h1;
        }
    }
    if let Some(n) = f("output_tokens") {
        out.output = n;
    }
    if let Some(c) = u["cost"].as_f64() {
        out.cost = Some(c);
    }
}

// ---- Google Antigravity: request shapes, model list and SSE parser --------

/// The current Antigravity models, from the CLI when it is installed (they
/// change often); the ids below are only a fallback.
const GOOGLE_MODEL_IDS: [&str; 6] = [
    "gemini-4-neon-high",
    "gemini-4-neon-low",
    "gemini-4-carbon-high",
    "claude-sonnet-5-5-high",
    "claude-opus-5-5-high",
    "gpt-oss-120b-medium",
];

/// Fallback when the ChatGPT backend's model list can't be read.
const CHATGPT_MODEL_IDS: [&str; 4] = ["gpt-6.3-astra", "gpt-6.2-sol", "gpt-6.2-astra", "gpt-6-luna"];

/// The backend omits models whose minimum Codex version is above
/// `client_version`, so a pinned real version goes stale (0.99.0 came back
/// with no usable models). atom doesn't depend on Codex client features, so
/// it asks as the newest client.
const CHATGPT_CLIENT_VERSION: &str = "999.0.0";

/// Include models hidden from the Codex picker.
fn chatgpt_listed(v: &Value) -> Vec<ModelInfo> {
    v["models"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|m| {
            let id = m["slug"].as_str().or(m["id"].as_str())?;
            Some(ModelInfo { id: id.into(), ctx: m["context_window"].as_u64().or_else(|| known_ctx(id)) })
        })
        .collect()
}

impl Api {
    /// Models the ChatGPT plan serves, from the Codex backend's own list
    /// (`{"models": [{"slug", "context_window"}]}`), else a fixed fallback.
    fn chatgpt_models(&mut self, limit: Duration) -> Res<Vec<ModelInfo>> {
        let url = format!("{}/models?client_version={CHATGPT_CLIENT_VERSION}", self.cfg.base_url);
        let mut req = self.http.get(&url).timeout(limit);
        for (k, v) in self.headers(false)? {
            req = req.set(k, &v);
        }
        let listed = req
            .call()
            .ok()
            .and_then(|r| serde_json::from_reader::<_, Value>(r.into_reader()).ok())
            .map(|v| chatgpt_listed(&v))
            .unwrap_or_default();
        if !listed.is_empty() {
            return Ok(listed);
        }
        Ok(CHATGPT_MODEL_IDS.iter().map(|id| ModelInfo { id: (*id).into(), ctx: known_ctx(id) }).collect())
    }
}

fn google_models() -> Vec<ModelInfo> {
    let listed = crate::config::agy_models();
    if !listed.is_empty() {
        return listed.iter().map(|id| ModelInfo { id: id.clone(), ctx: known_ctx(id) }).collect();
    }
    GOOGLE_MODEL_IDS.iter().map(|id| ModelInfo { id: (*id).into(), ctx: known_ctx(id) }).collect()
}

/// The configured endpoint first, then the other Antigravity root when the
/// base is an Antigravity endpoint (a custom proxy is used alone).
fn google_urls(base: &str) -> Vec<String> {
    let b = base.trim_end_matches('/').to_string();
    let pos = crate::config::ANTIGRAVITY_ENDPOINTS
        .iter()
        .position(|e| url_host(e).eq_ignore_ascii_case(url_host(&b)))
        // Configs saved against the retired sandbox root still fall forward.
        .or_else(|| url_host(&b).contains("cloudcode-pa").then_some(0));
    let mut out = vec![b];
    // Fall forward through the roots after the configured one; the sandbox
    // endpoint precedes production, never the other way round.
    if let Some(i) = pos {
        for e in crate::config::ANTIGRAVITY_ENDPOINTS.iter().skip(i + 1) {
            if !out.iter().any(|u| u == e) {
                out.push(e.to_string());
            }
        }
    }
    out
}

fn google_endpoint_down(e: &str) -> bool {
    e.starts_with("HTTP 403") || e.starts_with("HTTP 404") || e.starts_with("HTTP 503")
}

/// Canonical Anthropic-style messages → Gemini `contents`.
fn to_google_contents(msgs: &[Value]) -> Vec<Value> {
    use std::collections::HashMap;
    let mut names: HashMap<String, String> = HashMap::new();
    let mut out: Vec<Value> = vec![];
    for m in msgs {
        let role = if m["role"] == "assistant" { "model" } else { "user" };
        let mut parts: Vec<Value> = vec![];
        for b in blocks(m) {
            match b["type"].as_str().unwrap_or("") {
                "text" => {
                    if let Some(t) = b["text"].as_str().filter(|t| !t.is_empty()) {
                        parts.push(json!({"text": t}));
                    }
                }
                "document" => {
                    if let Some(n) = document_notice(&b) {
                        parts.push(json!({"text": n}));
                    }
                }
                "image" => {
                    if let Some(p) = google_image_part(&b) {
                        parts.push(p);
                    }
                }
                "tool_use" => {
                    let name = b["name"].as_str().unwrap_or("");
                    let id = b["id"].as_str().unwrap_or("");
                    if !id.is_empty() {
                        names.insert(id.to_string(), name.to_string());
                    }
                    let args = if b["input"].is_null() { json!({}) } else { b["input"].clone() };
                    let mut call = json!({"name": name, "args": args});
                    if !id.is_empty() {
                        call["id"] = id.into();
                    }
                    // Gemini history wants the signature the call arrived with. It is a
                    // sibling of `functionCall` in the part (the API rejects it inside),
                    // and Antigravity accepts this marker in place of a real one.
                    parts.push(json!({
                        "functionCall": call,
                        "thoughtSignature": "skip_thought_signature_validator"
                    }));
                }
                "tool_result" => {
                    let id = b["tool_use_id"].as_str().unwrap_or("");
                    let name = names.get(id).cloned().unwrap_or_else(|| "tool".into());
                    let mut resp = json!({"name": name, "response": {"result": result_text(&b["content"])}});
                    if !id.is_empty() {
                        resp["id"] = id.into();
                    }
                    parts.push(json!({"functionResponse": resp}));
                    for img in b["content"].as_array().into_iter().flatten() {
                        if let Some(p) = google_image_part(img) {
                            parts.push(p);
                        }
                    }
                }
                // Thinking blocks are dropped: Gemini re-derives them.
                _ => {}
            }
        }
        if parts.is_empty() {
            continue;
        }
        match out.last_mut().filter(|c| c["role"] == role) {
            Some(last) => last["parts"].as_array_mut().unwrap().extend(parts),
            None => out.push(json!({"role": role, "parts": parts})),
        }
    }
    out
}

fn google_image_part(b: &Value) -> Option<Value> {
    if b["type"] != "image" {
        return None;
    }
    let s = &b["source"];
    if s["type"].as_str() != Some("base64") {
        return None;
    }
    Some(json!({"inlineData": {"mimeType": s["media_type"].as_str()?, "data": s["data"].as_str()?}}))
}

/// The `tools` payload (Anthropic-style) → Gemini functionDeclarations,
/// dropping JSON-schema keys Gemini rejects.
fn google_tools(tools: &Value) -> Vec<Value> {
    let list = tools["tools"].as_array().or(tools.as_array());
    list.into_iter()
        .flatten()
        .filter_map(|t| {
            let name = t["name"].as_str()?;
            if name.is_empty() {
                return None;
            }
            let mut d = json!({"name": name});
            if let Some(desc) = t["description"].as_str().filter(|d| !d.is_empty()) {
                d["description"] = desc.into();
            }
            d["parameters"] = google_schema(&t["input_schema"]);
            Some(d)
        })
        .collect()
}

fn google_schema(v: &Value) -> Value {
    if !v.is_object() {
        return json!({"type": "object", "properties": {}});
    }
    let mut out = json!({});
    if let Some(t) = v["type"].as_str() {
        out["type"] = t.into();
    } else if let Some(a) = v["type"].as_array() {
        // `["string", "null"]` → `"string"`; Gemini has no nullable union.
        if let Some(t) = a.iter().filter_map(Value::as_str).find(|t| *t != "null") {
            out["type"] = t.into();
        }
    }
    if let Some(d) = v["description"].as_str() {
        out["description"] = d.into();
    }
    if let Some(c) = v.get("const") {
        out["enum"] = json!([c]);
        if out.get("type").is_none() {
            out["type"] = if c.is_number() { "number" } else if c.is_boolean() { "boolean" } else { "string" }.into();
        }
    }
    if let Some(e) = v["enum"].as_array() {
        out["enum"] = json!(e);
    }
    if let Some(r) = v["required"].as_array() {
        out["required"] = json!(r);
    }
    if let Some(p) = v["properties"].as_object() {
        let mut props = serde_json::Map::new();
        for (k, sub) in p {
            props.insert(k.clone(), google_schema(sub));
        }
        out["properties"] = Value::Object(props);
    }
    if v.get("items").is_some() {
        out["items"] = google_schema(&v["items"]);
    }
    for key in ["anyOf", "oneOf", "allOf"] {
        if let Some(a) = v[key].as_array() {
            out[key] = Value::Array(a.iter().map(google_schema).collect());
        }
    }
    if let Some(a) = v["additionalProperties"].as_object() {
        out["additionalProperties"] = google_schema(&Value::Object(a.clone()));
    } else if let Some(b) = v["additionalProperties"].as_bool() {
        out["additionalProperties"] = b.into();
    }
    out
}

fn read_google_usage(u: &Value, out: &mut Usage) {
    let f = |k: &str| u[k].as_u64();
    // Streaming chunks repeat running totals; assign, don't add.
    if let Some(n) = f("promptTokenCount") {
        out.input = n.saturating_sub(f("cachedContentTokenCount").unwrap_or(0));
    }
    if let Some(n) = f("cachedContentTokenCount") {
        out.cache_read = n;
    }
    if let Some(n) = f("candidatesTokenCount") {
        out.output = n;
    }
    if let Some(n) = f("thoughtsTokenCount") {
        out.reasoning = n;
    }
}

fn parse_google(mut r: impl BufRead, cancel: &AtomicBool, on: &mut dyn FnMut(Delta)) -> Res<Reply> {
    let mut content: Vec<Value> = vec![];
    let (mut text_at, mut think_at): (Option<usize>, Option<usize>) = (None, None);
    let mut seen_calls: Vec<String> = vec![];
    let mut usage = Usage::default();
    let mut stop = String::new();
    let mut id = String::new();
    let mut model = String::new();
    let mut calls = 0usize;
    let mut finished = false;
    let mut line = String::new();
    while next_line(&mut r, &mut line, finished, cancel, on)? {
        let Some(d) = sse_data(&line) else { continue };
        let Ok(v) = serde_json::from_str::<Value>(d) else { continue };
        let resp = if v.get("response").is_some_and(Value::is_object) { &v["response"] } else { &v };
        if resp["error"]["message"].is_string() || v["error"]["message"].is_string() {
            return Err(sse_error(&v, d));
        }
        if let Some(s) = resp["responseId"].as_str() {
            id = s.into();
        }
        if let Some(s) = resp["modelVersion"].as_str().filter(|s| !s.is_empty()) {
            model = s.into();
        }
        read_google_usage(&resp["usageMetadata"], &mut usage);
        let Some(cand) = resp["candidates"].as_array().and_then(|a| a.first()) else { continue };
        for p in cand["content"]["parts"].as_array().into_iter().flatten() {
            if let Some(t) = p["text"].as_str().filter(|t| !t.is_empty()) {
                if p["thought"].as_bool().unwrap_or(false) {
                    if think_at.is_none() {
                        on(Delta::Thinking);
                        content.push(json!({"type": "thinking", "thinking": ""}));
                        think_at = Some(content.len() - 1);
                    }
                    let i = think_at.unwrap();
                    append(&mut content[i], "thinking", t);
                    on(Delta::ThinkingText(t.into()));
                } else {
                    if text_at.is_none() {
                        on(Delta::TextStart);
                        content.push(json!({"type": "text", "text": ""}));
                        text_at = Some(content.len() - 1);
                    }
                    let i = text_at.unwrap();
                    append(&mut content[i], "text", t);
                    on(Delta::Text(t.into()));
                }
            }
            if p.get("functionCall").is_some_and(Value::is_object) {
                let c = &p["functionCall"];
                let name = c["name"].as_str().unwrap_or("").to_string();
                let input = if c["args"].is_null() { json!({}) } else { c["args"].clone() };
                let cid = c["id"].as_str().map(String::from).filter(|s| !s.is_empty()).unwrap_or_else(|| format!("google_call_{}", seen_calls.len() + 1));
                if seen_calls.contains(&cid) {
                    continue;
                }
                seen_calls.push(cid.clone());
                let b = json!({"type": "tool_use", "id": cid, "name": name, "input": input});
                on(Delta::Tool(name));
                content.push(b.clone());
                on(Delta::ToolReady(b));
                calls += 1;
            }
        }
        if let Some(f) = cand["finishReason"].as_str().filter(|f| !f.is_empty()) {
            finished = true;
            on(Delta::Ending);
            stop = match f {
                "STOP" => "end_turn",
                "MAX_TOKENS" => "max_tokens",
                "OTHER" => {
                    if calls > 0 {
                        "tool_use"
                    } else {
                        "end_turn"
                    }
                }
                // A garbled call is a glitch to retry, not the model declining.
                "MALFORMED_FUNCTION_CALL" | "UNEXPECTED_TOOL_CALL" | "MALFORMED_RESPONSE" => {
                    if calls > 0 {
                        "tool_use"
                    } else {
                        "malformed_tool_call"
                    }
                }
                _ => "refusal",
            }
            .into();
        }
    }
    if !finished && stop.is_empty() {
        if calls > 0 {
            stop = "tool_use".into();
        } else if content.is_empty() {
            return Err("stream ended unexpectedly (truncated SSE)".into());
        }
    }
    if calls > 0 && stop == "end_turn" {
        stop = "tool_use".into();
    }
    content.retain(|b| match b["type"].as_str() {
        Some("text") => b["text"].as_str().is_some_and(|t| !t.is_empty()),
        Some("thinking") => b["thinking"].as_str().is_some_and(|t| !t.is_empty()),
        _ => true,
    });
    Ok(Reply { id, model, content, stop, usage })
}

fn read_openai_usage(u: &Value, out: &mut Usage) {
    if !u.is_object() {
        return;
    }
    let cached = u["prompt_tokens_details"]["cached_tokens"]
        .as_u64()
        .or(u["prompt_cache_hit_tokens"].as_u64());
    let cache_write = u["cache_creation_input_tokens"]
        .as_u64()
        .or(u["prompt_tokens_details"]["cache_write_tokens"].as_u64());
    if let Some(n) = cached {
        out.cache_read = n;
    }
    if let Some(n) = cache_write {
        out.cache_write = n;
    }
    if let Some(pt) = u["prompt_tokens"].as_u64() {
        out.input = pt.saturating_sub(out.cache_read).saturating_sub(out.cache_write);
    }
    if let Some(ct) = u["completion_tokens"].as_u64() {
        out.output = ct;
    }
    if let Some(rt) = u["completion_tokens_details"]["reasoning_tokens"].as_u64() {
        out.reasoning = rt;
    }
    if let Some(c) = u["cost"].as_f64() {
        out.cost = Some(c);
    }
}

fn parse_openai(mut r: impl BufRead, cancel: &AtomicBool, on: &mut dyn FnMut(Delta)) -> Res<Reply> {
    let (mut text, mut reasoning) = (String::new(), String::new());
    #[derive(Default)]
    struct Call { id: String, name: String, args: String }
    let mut calls: Vec<Call> = vec![];
    let mut next_ready = 0;
    let (mut usage, mut finish, mut id, mut model, mut thinking, mut done) =
        (Usage::default(), String::new(), String::new(), String::new(), false, false);
    let mut line = String::new();
    while next_line(&mut r, &mut line, !finish.is_empty(), cancel, on)? {
        let Some(d) = sse_data(&line) else { continue };
        if d == "[DONE]" {
            done = true;
            break;
        }
        let Ok(v) = serde_json::from_str::<Value>(d) else { continue };
        if v.get("error").is_some_and(|e| !e.is_null()) {
            return Err(sse_error(&v, d));
        }
        if id.is_empty() {
            if let Some(s) = v["id"].as_str() {
                id = s.into();
            }
        }
        if model.is_empty() {
            if let Some(s) = v["model"].as_str() {
                model = s.into();
            }
        }
        read_openai_usage(&v["usage"], &mut usage);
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
            reasoning.push_str(r);
            on(Delta::ThinkingText(r.into()));
        }
        let chunks = dl["tool_calls"].as_array().map(Vec::as_slice).unwrap_or_default();
        for (pos, tc) in chunks.iter().enumerate() {
            let cid = tc["id"].as_str().filter(|s| !s.is_empty());
            let name = tc["function"]["name"].as_str().filter(|s| !s.is_empty());
            let i = match tc["index"].as_u64() {
                Some(idx) => idx as usize,
                None if cid.is_some() => calls.iter().position(|c| Some(c.id.as_str()) == cid).unwrap_or(calls.len()),
                None if name.is_some() => calls.len(),
                None if chunks.len() > 1 => pos,
                None => calls.len().saturating_sub(1),
            };
            if i >= 256 { return Err("invalid tool index (limit 256)".into()); }
            if calls.len() <= i { calls.resize_with(i + 1, Call::default); }
            let call = &mut calls[i];
            if let Some(cid) = cid {
                if !call.id.is_empty() && call.id != cid {
                    return Err(format!("conflicting tool IDs at index {i}"));
                }
                call.id = cid.into();
            }
            if let Some(n) = name.filter(|n| call.name != *n) {
                call.name.push_str(n);
                on(Delta::Tool(n.into()));
            }
            let args = &tc["function"]["arguments"];
            if let Some(fragment) = args.as_str() {
                call.args.push_str(fragment);
                on(Delta::Args(fragment.len()));
            } else if args.is_object() {
                call.args = args.to_string();
            }
        }
        // Streams can interleave arguments. Offer only the complete ordered
        // prefix, so a later read never overtakes an unfinished write.
        while next_ready + 1 < calls.len() {
            let call = &calls[next_ready];
            if call.id.is_empty() || call.name.is_empty() { break; }
            let Ok(input) = serde_json::from_str::<Value>(&call.args) else { break };
            if !input.is_object() { break; }
            on(Delta::ToolReady(json!({"type":"tool_use","id":call.id,"name":call.name,"input":input})));
            next_ready += 1;
        }
        if let Some(f) = ch["finish_reason"].as_str() {
            // OpenRouter's word for a provider that failed on it.
            if f == "error" {
                return Err("stream error: upstream stream failed".into());
            }
            finish = f.into();
            if !f.is_empty() {
                on(Delta::Ending);
            }
        }
    }
    if !done && finish.is_empty() {
        return Err("stream ended unexpectedly (truncated SSE)".into());
    }
    let mut content = vec![];
    if !reasoning.is_empty() {
        content.push(json!({"type": "thinking", "thinking": reasoning, "openai_reasoning": true}));
    }
    if !text.is_empty() {
        content.push(json!({"type": "text", "text": text}));
    }
    for (i, Call { id: cid, name, args }) in calls.iter().enumerate().filter(|(_, c)| !c.name.is_empty()) {
        let cid = if cid.is_empty() { format!("call_{i}") } else { cid.clone() };
        content.push(json!({"type": "tool_use", "id": cid, "name": name, "input": parse_input(args)}));
    }
    let stop = if content.iter().any(|b| b["type"] == "tool_use") {
        "tool_use"
    } else if finish == "length" {
        "max_tokens"
    } else if finish == "content_filter" {
        "refusal"
    } else {
        "end_turn"
    };
    Ok(Reply { id, model, content, stop: stop.into(), usage })
}

fn read_responses_usage(u: &Value, out: &mut Usage) {
    if !u.is_object() {
        return;
    }
    if let Some(n) = u["input_tokens_details"]["cached_tokens"].as_u64() {
        out.cache_read = n;
    }
    if let Some(it) = u["input_tokens"].as_u64() {
        out.input = it.saturating_sub(out.cache_read).saturating_sub(out.cache_write);
    }
    if let Some(ot) = u["output_tokens"].as_u64() {
        out.output = ot;
    }
    if let Some(rt) = u["output_tokens_details"]["reasoning_tokens"].as_u64() {
        out.reasoning = rt;
    }
    if let Some(c) = u["cost"].as_f64() {
        out.cost = Some(c);
    }
}

fn extract_reasoning_summary(item: &Value) -> String {
    item["summary"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|p| p["text"].as_str())
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join("\n\n")
        })
        .unwrap_or_default()
}

enum RespItem {
    Empty,
    Reasoning {
        summary: String,
        item: Option<Value>,
    },
    Message {
        text: String,
        refusal: String,
        text_started: bool,
    },
    FunctionCall {
        call_id: String,
        name: String,
        args: String,
        tool_announced: bool,
        ready_emitted: bool,
        incomplete: bool,
    },
}

fn ensure_resp_slot(items: &mut Vec<RespItem>, idx: usize) -> bool {
    if idx >= 1024 {
        return false;
    }
    if items.len() <= idx {
        items.resize_with(idx + 1, || RespItem::Empty);
    }
    true
}

fn finalize_resp_item(
    items: &mut Vec<RespItem>,
    idx: usize,
    item: &Value,
    allow_tool_ready: bool,
    on: &mut dyn FnMut(Delta),
) {
    if !ensure_resp_slot(items, idx) {
        return;
    }
    match item["type"].as_str().unwrap_or("") {
        "reasoning" => {
            let mut summary = match &mut items[idx] {
                RespItem::Reasoning { summary, .. } => std::mem::take(summary),
                _ => String::new(),
            };
            if summary.is_empty() {
                summary = extract_reasoning_summary(item);
            }
            items[idx] = RespItem::Reasoning { summary, item: Some(item.clone()) };
        }
        "message" => {
            let (mut text, mut refusal, mut text_started) = match &mut items[idx] {
                RespItem::Message { text, refusal, text_started } => {
                    (std::mem::take(text), std::mem::take(refusal), *text_started)
                }
                _ => (String::new(), String::new(), false),
            };
            if let Some(parts) = item["content"].as_array() {
                if text.is_empty() {
                    let joined: String = parts
                        .iter()
                        .filter(|p| p["type"] == "output_text" || p["type"] == "text")
                        .filter_map(|p| p["text"].as_str())
                        .collect();
                    if !joined.is_empty() {
                        if !text_started {
                            text_started = true;
                            on(Delta::TextStart);
                        }
                        on(Delta::Text(joined.clone()));
                        text = joined;
                    }
                }
                if refusal.is_empty() {
                    refusal = parts
                        .iter()
                        .filter(|p| p["type"] == "refusal")
                        .filter_map(|p| p["refusal"].as_str().or(p["text"].as_str()))
                        .collect();
                }
            }
            items[idx] = RespItem::Message { text, refusal, text_started };
        }
        "function_call" => {
            let (mut call_id, mut name, mut args, mut tool_announced, mut ready_emitted, mut incomplete) =
                match &mut items[idx] {
                    RespItem::FunctionCall { call_id, name, args, tool_announced, ready_emitted, incomplete } => (
                        std::mem::take(call_id),
                        std::mem::take(name),
                        std::mem::take(args),
                        *tool_announced,
                        *ready_emitted,
                        *incomplete,
                    ),
                    _ => (String::new(), String::new(), String::new(), false, false, false),
                };
            if !allow_tool_ready || item["status"].as_str() == Some("incomplete") {
                incomplete = true;
            }
            if let Some(cid) = item["call_id"].as_str().filter(|s| !s.is_empty()) {
                call_id = cid.into();
            } else if call_id.is_empty() {
                if let Some(cid) = item["id"].as_str().filter(|s| !s.is_empty()) {
                    call_id = cid.into();
                }
            }
            if let Some(n) = item["name"].as_str().filter(|s| !s.is_empty()) {
                name = n.into();
            }
            if let Some(a) = item["arguments"].as_str().filter(|s| !s.is_empty()) {
                args = a.into();
            }
            if !name.is_empty() && !incomplete {
                if !tool_announced {
                    tool_announced = true;
                    on(Delta::Tool(name.clone()));
                }
                // Deferring to the scheduler is safer than starting a read
                // before an earlier call has disclosed its file or action.
                let pending_before = items[..idx].iter().any(|earlier| matches!(earlier,
                    RespItem::Empty | RespItem::FunctionCall { ready_emitted: false, .. }
                ));
                if !ready_emitted && !pending_before {
                    ready_emitted = true;
                    let cid = if call_id.is_empty() { format!("call_{idx}") } else { call_id.clone() };
                    on(Delta::ToolReady(json!({"type": "tool_use", "id": cid, "name": name, "input": parse_input(&args)})));
                }
            }
            items[idx] = RespItem::FunctionCall { call_id, name, args, tool_announced, ready_emitted, incomplete };
        }
        _ => {}
    }
}

fn parse_responses(mut r: impl BufRead, cancel: &AtomicBool, on: &mut dyn FnMut(Delta)) -> Res<Reply> {
    let mut items: Vec<RespItem> = vec![];
    let mut usage = Usage::default();
    let (mut id, mut model) = (String::new(), String::new());
    let mut finished = false;
    let mut incomplete_reason: Option<String> = None;
    let mut last_event = String::new();

    let mut line = String::new();
    while next_line(&mut r, &mut line, false, cancel, on)? {
        if line.trim().is_empty() {
            last_event.clear();
            continue;
        }
        if let Some(ev) = line.strip_prefix("event:").map(str::trim) {
            last_event.clear();
            last_event.push_str(ev);
            continue;
        }
        let Some(d) = sse_data(&line) else { continue };
        if d == "[DONE]" {
            break;
        }
        let Ok(v) = serde_json::from_str::<Value>(d) else { continue };
        let ev_type = v["type"].as_str().unwrap_or(last_event.as_str()).to_string();
        last_event.clear();

        match ev_type.as_str() {
            "response.created" | "response.in_progress" => {
                let resp = &v["response"];
                if let Some(s) = resp["id"].as_str().filter(|s| !s.is_empty()) {
                    id = s.into();
                }
                if let Some(s) = resp["model"].as_str().filter(|s| !s.is_empty()) {
                    model = s.into();
                }
            }
            "response.output_item.added" => {
                let idx = v["output_index"].as_u64().map_or(items.len(), |n| n as usize);
                if !ensure_resp_slot(&mut items, idx) {
                    continue;
                }
                let item = &v["item"];
                match item["type"].as_str().unwrap_or("") {
                    "reasoning" => {
                        on(Delta::Thinking);
                        items[idx] = RespItem::Reasoning { summary: extract_reasoning_summary(item), item: None };
                    }
                    "message" => {
                        items[idx] = RespItem::Message { text: String::new(), refusal: String::new(), text_started: false };
                    }
                    "function_call" => {
                        let call_id = item["call_id"].as_str().or(item["id"].as_str()).unwrap_or("").to_string();
                        let name = item["name"].as_str().unwrap_or("").to_string();
                        let args = item["arguments"].as_str().unwrap_or("").to_string();
                        let incomplete = item["status"].as_str() == Some("incomplete");
                        let tool_announced = !name.is_empty() && !incomplete;
                        if tool_announced {
                            on(Delta::Tool(name.clone()));
                        }
                        items[idx] = RespItem::FunctionCall {
                            call_id,
                            name,
                            args,
                            tool_announced,
                            ready_emitted: false,
                            incomplete,
                        };
                    }
                    _ => {}
                }
            }
            "response.reasoning_summary_part.added" => {
                let idx = v["output_index"].as_u64().map_or(items.len().saturating_sub(1), |n| n as usize);
                if let Some(RespItem::Reasoning { summary, .. }) = items.get_mut(idx) {
                    if !summary.is_empty() && !summary.ends_with('\n') {
                        summary.push_str("\n\n");
                        on(Delta::ThinkingText("\n\n".into()));
                    }
                }
            }
            "response.reasoning_summary_text.delta" => {
                let delta = v["delta"].as_str().unwrap_or("");
                if delta.is_empty() {
                    continue;
                }
                let idx = v["output_index"].as_u64().map_or(items.len().saturating_sub(1), |n| n as usize);
                if !ensure_resp_slot(&mut items, idx) {
                    continue;
                }
                if matches!(items[idx], RespItem::Empty) {
                    on(Delta::Thinking);
                    items[idx] = RespItem::Reasoning { summary: String::new(), item: None };
                }
                if let RespItem::Reasoning { summary, .. } = &mut items[idx] {
                    summary.push_str(delta);
                    on(Delta::ThinkingText(delta.into()));
                }
            }
            "response.reasoning_summary_text.done" => {
                let text = v["text"].as_str().unwrap_or("");
                if text.is_empty() {
                    continue;
                }
                let idx = v["output_index"].as_u64().map_or(items.len().saturating_sub(1), |n| n as usize);
                if let Some(RespItem::Reasoning { summary, .. }) = items.get_mut(idx) {
                    if summary.is_empty() {
                        summary.push_str(text);
                        on(Delta::ThinkingText(text.into()));
                    }
                }
            }
            "response.output_text.delta" => {
                let delta = v["delta"].as_str().unwrap_or("");
                if delta.is_empty() {
                    continue;
                }
                let idx = v["output_index"].as_u64().map_or(items.len().saturating_sub(1), |n| n as usize);
                if !ensure_resp_slot(&mut items, idx) {
                    continue;
                }
                if matches!(items[idx], RespItem::Empty) {
                    on(Delta::TextStart);
                    items[idx] = RespItem::Message { text: String::new(), refusal: String::new(), text_started: true };
                }
                if let RespItem::Message { text, text_started, .. } = &mut items[idx] {
                    if !*text_started {
                        *text_started = true;
                        on(Delta::TextStart);
                    }
                    text.push_str(delta);
                    on(Delta::Text(delta.into()));
                }
            }
            "response.output_text.done" => {
                let full = v["text"].as_str().unwrap_or("");
                if full.is_empty() {
                    continue;
                }
                let idx = v["output_index"].as_u64().map_or(items.len().saturating_sub(1), |n| n as usize);
                if let Some(RespItem::Message { text, text_started, .. }) = items.get_mut(idx) {
                    if text.is_empty() {
                        if !*text_started {
                            *text_started = true;
                            on(Delta::TextStart);
                        }
                        text.push_str(full);
                        on(Delta::Text(full.into()));
                    }
                }
            }
            "response.refusal.delta" => {
                let delta = v["delta"].as_str().unwrap_or("");
                let idx = v["output_index"].as_u64().map_or(items.len().saturating_sub(1), |n| n as usize);
                if ensure_resp_slot(&mut items, idx) {
                    if matches!(items[idx], RespItem::Empty) {
                        items[idx] = RespItem::Message { text: String::new(), refusal: String::new(), text_started: false };
                    }
                    if let RespItem::Message { refusal, .. } = &mut items[idx] {
                        refusal.push_str(delta);
                    }
                }
            }
            "response.function_call_arguments.delta" => {
                let delta = v["delta"].as_str().unwrap_or("");
                let idx = v["output_index"].as_u64().map_or(items.len().saturating_sub(1), |n| n as usize);
                if let Some(RespItem::FunctionCall { args, .. }) = items.get_mut(idx) {
                    args.push_str(delta);
                    on(Delta::Args(delta.len()));
                }
            }
            "response.function_call_arguments.done" => {
                if let Some(full) = v["arguments"].as_str() {
                    let idx = v["output_index"].as_u64().map_or(items.len().saturating_sub(1), |n| n as usize);
                    if let Some(RespItem::FunctionCall { args, .. }) = items.get_mut(idx) {
                        *args = full.into();
                    }
                }
            }
            "response.output_item.done" => {
                let idx = v["output_index"].as_u64().map_or(items.len().saturating_sub(1), |n| n as usize);
                finalize_resp_item(&mut items, idx, &v["item"], true, on);
            }
            "response.completed" | "response.incomplete" => {
                let is_incomplete = ev_type == "response.incomplete";
                let resp = &v["response"];
                if id.is_empty() {
                    if let Some(s) = resp["id"].as_str().filter(|s| !s.is_empty()) {
                        id = s.into();
                    }
                }
                if model.is_empty() {
                    if let Some(s) = resp["model"].as_str().filter(|s| !s.is_empty()) {
                        model = s.into();
                    }
                }
                read_responses_usage(&resp["usage"], &mut usage);
                // Backfill items if output_item.done was omitted or reasoning encrypted_content only appeared here.
                if let Some(arr) = resp["output"].as_array() {
                    for (idx, it) in arr.iter().enumerate() {
                        let it_incomplete = is_incomplete || it["status"].as_str() == Some("incomplete");
                        if it_incomplete && it["type"] == "function_call" {
                            if let Some(RespItem::FunctionCall { incomplete, ready_emitted, .. }) = items.get_mut(idx) {
                                if !*ready_emitted {
                                    *incomplete = true;
                                }
                            }
                            continue;
                        }
                        let needs_fill = match items.get(idx) {
                            None | Some(RespItem::Empty) => true,
                            Some(RespItem::Reasoning { item: None, .. }) => true,
                            Some(RespItem::Reasoning { item: Some(ex), .. })
                                if ex["encrypted_content"].is_null() && !it["encrypted_content"].is_null() =>
                            {
                                true
                            }
                            Some(RespItem::Message { text, refusal, .. }) => text.is_empty() && refusal.is_empty(),
                            Some(RespItem::FunctionCall { ready_emitted: false, .. }) => true,
                            _ => false,
                        };
                        if needs_fill {
                            finalize_resp_item(&mut items, idx, it, !is_incomplete, on);
                        }
                    }
                }
                if is_incomplete {
                    for it in &mut items {
                        if let RespItem::FunctionCall { ready_emitted: false, incomplete, .. } = it {
                            *incomplete = true;
                        }
                    }
                    let reason = resp["incomplete_details"]["reason"].as_str().unwrap_or("max_output_tokens");
                    incomplete_reason = Some(reason.into());
                }
                finished = true;
                break;
            }
            "ping" | "keepalive" => on(Delta::Beat),
            "response.failed" | "error" => return Err(sse_error(&v, d)),
            "response.cancelled" => return Err("stream error: response cancelled".into()),
            _ => {
                if v.get("error").is_some_and(|e| !e.is_null()) {
                    return Err(sse_error(&v, d));
                }
            }
        }
    }

    if !finished {
        return Err("stream ended unexpectedly (truncated SSE)".into());
    }

    let mut content = vec![];
    let mut saw_refusal = false;
    for (idx, it) in items.into_iter().enumerate() {
        match it {
            RespItem::Empty => {}
            RespItem::Reasoning { summary, item } => {
                if item.is_some() || !summary.is_empty() {
                    let mut blk = json!({"type": "thinking", "thinking": summary});
                    if let Some(raw_item) = item {
                        blk["openai_item"] = raw_item;
                    }
                    content.push(blk);
                }
            }
            RespItem::Message { text, refusal, .. } => {
                if !text.is_empty() {
                    content.push(json!({"type": "text", "text": text}));
                }
                if !refusal.is_empty() {
                    saw_refusal = true;
                }
            }
            RespItem::FunctionCall { call_id, name, args, incomplete, .. } => {
                if !name.is_empty() && !incomplete {
                    let cid = if call_id.is_empty() { format!("call_{idx}") } else { call_id };
                    content.push(json!({"type": "tool_use", "id": cid, "name": name, "input": parse_input(&args)}));
                }
            }
        }
    }

    let has_tools = content.iter().any(|b| b["type"] == "tool_use");
    let stop = match incomplete_reason.as_deref() {
        Some("content_filter") => "refusal",
        Some(_) => "max_tokens",
        None if has_tools => "tool_use",
        None if saw_refusal && !content.iter().any(|b| b["type"] == "text") => "refusal",
        None => "end_turn",
    };
    Ok(Reply { id, model, content, stop: stop.into(), usage })
}

#[cfg(test)]
mod tests {

    #[test]
    fn chatgpt_body_is_stateless() {
        let mut cfg = test_cfg(Auth::ChatGpt, crate::config::CHATGPT_BASE, "gpt-5.2-codex");
        cfg.max_tokens = 32_000;
        let mut api = Api::new(cfg);
        assert!(api.use_responses() && !api.cache_key.is_empty());
        api.resp_prev = Some("resp_1".into());
        api.resp_sent = 1;
        let msgs = vec![
            json!({"role": "user", "content": [{"type": "text", "text": "hi"}]}),
            json!({"role": "assistant", "content": [
                {"type": "thinking", "thinking": "t", "openai_item": {"type": "reasoning", "id": "rs_1", "encrypted_content": "e", "summary": []}},
                {"type": "text", "text": "hello"}
            ]}),
            json!({"role": "user", "content": [{"type": "text", "text": "again"}]}),
        ];
        let b: Value = serde_json::from_str(&api.responses_body_with("sys", &json!([]), &msgs, None, 0)).unwrap();
        assert_eq!(b["store"], false);
        assert!(b.get("max_output_tokens").is_none() && b.get("previous_response_id").is_none());
        assert_eq!(b["prompt_cache_key"], api.cache_key.as_str());
        assert_eq!(b["input"][1]["type"], "reasoning");
        assert!(b["input"][1].get("id").is_none());
        assert_eq!(b["input"][1]["encrypted_content"], "e");
        let r = api.keep_response(Reply { id: "resp_2".into(), model: String::new(), content: vec![json!({"type": "text", "text": "x"})], stop: "end_turn".into(), usage: Usage::default() }, 3);
        assert_eq!(r.id, "resp_2");
        assert!(api.resp_prev.is_none());
    }
    use super::*;

    #[test]
    fn chatgpt_models_include_hidden() {
        let v = json!({"models": [
            {"slug": "gpt-6.3-astra", "visibility": "list", "context_window": 272000},
            {"slug": "codex-auto-review", "visibility": "hide", "context_window": 272000},
            {"slug": "gpt-6-luna"}
        ]});
        let ids: Vec<_> = chatgpt_listed(&v).into_iter().map(|m| (m.id, m.ctx)).collect();
        assert_eq!(ids[0], ("gpt-6.3-astra".to_string(), Some(272000)));
        assert_eq!(ids.len(), 3);
        assert_eq!(ids[1].0, "codex-auto-review");
        assert_eq!(ids[2].0, "gpt-6-luna");
    }

    fn test_cfg(auth: Auth, base_url: &str, model: &str) -> Config {
        Config {
            raw: Value::Null,
            auth,
            base_url: base_url.into(),
            api_key: String::new(),
            model: model.into(),
            max_tokens: 100,
            effort: None,
            compact_at: 1,
            fallbacks: false,
            threads: false,
            eager: false,
            fast: false,
            keepalive_min: 0,
            compact_auto: false,
            compact_cap: 1,
            search: Default::default(),
            subagent_model: None,
            show_thinking: true,
        }
    }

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
    fn parallel_calls_on_anthropic_google_and_responses() {
        let c = AtomicBool::new(false);
        let anthropic = r#"data: {"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"a","name":"write","input":{"path":"x","content":"new"}}}
data: {"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"b","name":"read","input":{"path":"x"}}}
data: {"type":"content_block_stop","index":1}
data: {"type":"content_block_stop","index":0}
data: {"type":"message_stop"}
"#;
        let mut order = vec![];
        let r = parse_anthropic(anthropic.as_bytes(), &c, &mut |d| {
            if let Delta::ToolReady(b) = d {
                order.push(b);
            }
        })
        .unwrap();
        assert_eq!(r.content.len(), 2);
        assert_eq!(order, r.content);
        assert_eq!(order[0]["input"]["content"], "new");

        let google = r#"data: {"response":{"candidates":[{"content":{"parts":[{"functionCall":{"name":"read","args":{"path":"a"}}},{"functionCall":{"name":"read","args":{"path":"b"}}}]},"finishReason":"STOP"}]}}
"#;
        let (r, _, n) = collect(|on| parse_google(google.as_bytes(), &c, on));
        assert_eq!(n, 2);
        assert_ne!(r.content[0]["id"], r.content[1]["id"]);

        let responses = r#"data: {"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","call_id":"first","name":"write"}}
data: {"type":"response.output_item.done","output_index":1,"item":{"type":"function_call","call_id":"second","name":"read","arguments":"{\"path\":\"x\"}"}}
data: {"type":"response.output_item.done","output_index":0,"item":{"type":"function_call","call_id":"first","name":"write","arguments":"{\"path\":\"x\",\"content\":\"new\"}"}}
data: {"type":"response.completed","response":{"status":"completed","id":"resp"}}
"#;
        let mut ready = vec![];
        let r = parse_responses(responses.as_bytes(), &c, &mut |d| {
            if let Delta::ToolReady(b) = d {
                ready.push(b);
            }
        })
        .unwrap();
        assert_eq!(r.content.len(), 2);
        assert_eq!(ready[0]["id"], "first");
        assert_eq!(r.content[1]["id"], "second");
    }

    #[test]
    fn parallel_streams_do_not_start_incomplete_calls() {
        let mut sse = String::new();
        for chunks in [
            json!([{"id":"a","index":0,"function":{"name":"read","arguments":""}},
                   {"id":"b","index":1,"function":{"name":"grep","arguments":"{\"pattern\":"}}]),
            json!([{"id":"b","function":{"arguments":"\"thing\"}"}}]),
            json!([{"id":"a","function":{"arguments":"{\"path\":\"lib.rs\"}"}}]),
            json!([{"id":"c","function":{"name":"read","arguments":{"path":"main.rs"}}}]),
        ] {
            sse += &format!("data: {}\n\n", json!({"choices":[{"delta":{"tool_calls":chunks}}]}));
        }
        sse += "data: [DONE]\n";
        let mut early = vec![];
        let r = parse_openai(sse.as_bytes(), &AtomicBool::new(false), &mut |d| {
            if let Delta::ToolReady(b) = d {
                early.push(b);
            }
        })
        .unwrap();
        assert_eq!(r.content.len(), 3);
        assert_eq!(early, r.content[..2]);
        assert_eq!(early[0]["input"]["path"], "lib.rs");
        assert_eq!(early[1]["input"]["pattern"], "thing");
        assert_eq!(r.content[2]["input"]["path"], "main.rs");
    }

    #[test]
    fn parallel_hint_only_when_tools_are_enabled() {
        let mut api = Api::new(test_cfg(Auth::OpenAI, "https://api.openai.com/v1", "m"));
        for enabled in [true, false] {
            let tools = if enabled { json!([{"name":"read","input_schema":{}}]) } else { json!([]) };
            for body in [api.openai_body("sys", &tools, &[]), api.responses_body("sys", &tools, &[])] {
                let b: Value = serde_json::from_str(&body).unwrap();
                assert_eq!(b.get("parallel_tool_calls").and_then(Value::as_bool), enabled.then_some(true));
            }
        }
        assert!(!api.disable_parallel_hint("HTTP 400: unrelated error"));
        assert!(api.disable_parallel_hint("HTTP 400: unsupported parallel_tool_calls"));
        let b: Value = serde_json::from_str(&api.responses_body("sys", &json!([{"name":"read"}]), &[])).unwrap();
        assert!(b.get("parallel_tool_calls").is_none());
    }

    #[test]
    fn openai_stream() {
        let sse = r#"data: {"id":"chatcmpl-1","model":"gpt-4o","choices":[{"delta":{"content":"Hi"}}]}
data: {"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c1","function":{"name":"read","arguments":"{\"pa"}}]}}]}
data: {"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"name":"","arguments":"th\":\"a\"}"}}]}}]}
data: {"choices":[{"delta":{"tool_calls":[{"index":1,"id":"c2","function":{"name":"read","arguments":"{\"path\":\"b\"}"}}]},"finish_reason":"tool_calls"}]}
data: {"choices":[],"usage":{"prompt_tokens":50,"completion_tokens":9,"prompt_tokens_details":{"cached_tokens":40}}}
data: [DONE]
"#;
        let c = AtomicBool::new(false);
        let (r, text, ready) = collect(|on| parse_openai(sse.as_bytes(), &c, on));
        assert_eq!(text, "Hi");
        assert_eq!((r.id.as_str(), r.model.as_str()), ("chatcmpl-1", "gpt-4o"));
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
        mark_at(&mut m, 0, true, None);
        assert!(m[0]["content"][0]["cache_control"].is_object());
        mark_at(&mut m, 0, false, None);
        assert_eq!(m[0], json!({"role": "user", "content": [{"type": "text", "text": "hi"}]}));
    }

    #[test]
    fn mark_at_skips_thinking_and_empty_text_and_respects_ttl() {
        let mut m = vec![json!({
            "role": "assistant",
            "content": [
                {"type": "text", "text": "hello"},
                {"type": "thinking", "thinking": "hmm", "signature": "s"},
                {"type": "redacted_thinking", "data": "x"},
                {"type": "text", "text": ""}
            ]
        })];
        mark_at(&mut m, 0, true, Some("1h"));
        assert_eq!(m[0]["content"][0]["cache_control"], json!({"type": "ephemeral", "ttl": "1h"}));
        assert!(m[0]["content"][1].get("cache_control").is_none());
        assert!(m[0]["content"][3].get("cache_control").is_none());
        mark_at(&mut m, 0, false, Some("1h"));
        assert!(m[0]["content"][0].get("cache_control").is_none());
    }

    #[test]
    fn anthropic_plain_places_two_rolling_breakpoints_and_unmarks_both() {
        let mut cfg = test_cfg(Auth::Anthropic, "https://api.anthropic.com", "claude-sonnet-4-6");
        cfg.raw = json!({"cache_ttl": "1h"});
        let api = Api::new(cfg);
        let mut msgs = vec![
            json!({"role": "user", "content": [{"type": "text", "text": "u1"}]}),
            json!({"role": "assistant", "content": [{"type": "text", "text": "a1"}]}),
            json!({"role": "user", "content": [{"type": "text", "text": "u2"}]}),
        ];
        let body: Value = serde_json::from_str(&api.anthropic_body("sys", &json!([]), &mut msgs, &Mode::Plain, Some(2), false)).unwrap();
        assert_eq!(body["system"][0]["cache_control"], json!({"type": "ephemeral", "ttl": "1h"}));
        assert_eq!(body["messages"][0]["content"][0]["cache_control"], json!({"type": "ephemeral", "ttl": "1h"}));
        assert!(body["messages"][1]["content"][0].get("cache_control").is_none());
        assert_eq!(body["messages"][2]["content"][0]["cache_control"], json!({"type": "ephemeral", "ttl": "1h"}));
        // Both breakpoints cleanly removed from msgs after serialization.
        assert!(msgs[0]["content"][0].get("cache_control").is_none());
        assert!(msgs[2]["content"][0].get("cache_control").is_none());
        // claude-sonnet-4-6 thinks by default.
        assert_eq!(body["thinking"]["type"], "adaptive");
    }

    #[test]
    fn ping_body_keeps_prefix() {
        let mut cfg = test_cfg(Auth::Anthropic, "x", "m");
        cfg.effort = Some("high".into());
        cfg.threads = true;
        cfg.keepalive_min = 30;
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
    fn truncated_sse_is_detected() {
        let c = AtomicBool::new(false);
        let partial_ant = "data: {\"type\":\"message_start\",\"message\":{\"id\":\"m1\",\"model\":\"m\",\"usage\":{}}}\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"t1\",\"name\":\"bash\",\"input\":{}}}\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"cmd\\\"\"}}\n";
        let err = parse_anthropic(partial_ant.as_bytes(), &c, &mut |_| {}).err().unwrap();
        assert!(err.contains("truncated SSE"), "{err}");

        let partial_oa = "data: {\"choices\":[{\"delta\":{\"content\":\"half\"}}]}\n";
        let err2 = parse_openai(partial_oa.as_bytes(), &c, &mut |_| {}).err().unwrap();
        assert!(err2.contains("truncated SSE"), "{err2}");
    }

    /// What the network does after the last byte of `sse` arrived.
    struct After(Option<std::io::ErrorKind>);
    impl std::io::Read for After {
        fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
            Err(self.0.expect("read past the end marker").into())
        }
    }
    fn wire(sse: &'static str, then: Option<std::io::ErrorKind>) -> impl BufRead {
        BufReader::new(std::io::Read::chain(sse.as_bytes(), After(then)))
    }

    const OPENAI_HI: &str = "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"},\"finish_reason\":\"stop\"}]}\n\n";
    const ANTHROPIC_HI: &str = "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"hi\"}}\n\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"}}\n\n";

    #[test]
    fn a_reply_is_over_at_its_end_marker() {
        // Some servers keep the body open for a while after it: reading on would hang there.
        let c = AtomicBool::new(false);
        let openai: &'static str = format!("{OPENAI_HI}data: [DONE]\n\n").leak();
        let anthropic: &'static str = format!("{ANTHROPIC_HI}data: {{\"type\":\"message_stop\"}}\n\n").leak();
        let responses = "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"r\",\"status\":\"completed\",\"output\":[]}}\n\n";
        assert_eq!(parse_openai(wire(openai, None), &c, &mut |_| {}).unwrap().stop, "end_turn");
        assert_eq!(parse_anthropic(wire(anthropic, None), &c, &mut |_| {}).unwrap().stop, "end_turn");
        assert_eq!(parse_responses(wire(responses, None), &c, &mut |_| {}).unwrap().id, "r");
    }

    #[test]
    fn a_break_after_the_finish_reason_loses_nothing() {
        let c = AtomicBool::new(false);
        let reset = Some(std::io::ErrorKind::ConnectionReset);
        let google = "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"hi\"}]},\"finishReason\":\"STOP\"}]}\n\n";
        for r in [
            parse_openai(wire(OPENAI_HI, reset), &c, &mut |_| {}),
            parse_anthropic(wire(ANTHROPIC_HI, reset), &c, &mut |_| {}),
            parse_google(wire(google, reset), &c, &mut |_| {}),
        ] {
            let r = r.unwrap();
            assert_eq!((r.content[0]["text"].as_str(), r.stop.as_str()), (Some("hi"), "end_turn"));
        }
        // Before it, the reply is incomplete.
        let half = "data: {\"choices\":[{\"delta\":{\"content\":\"ha\"}}]}\n\n";
        assert!(parse_openai(wire(half, reset), &c, &mut |_| {}).err().unwrap().starts_with("stream: "));
    }

    #[test]
    fn error_events_name_the_error_and_only_passing_ones_are_retried() {
        let c = AtomicBool::new(false);
        let err = |e: Value| parse_openai(format!("data: {}\n\n", json!({"error": e})).as_bytes(), &c, &mut |_| {}).err().unwrap();
        let e = err(json!({"message": "Boom", "type": "api_error", "code": 500}));
        assert_eq!(e, "stream error: Boom [500 api_error]");
        assert!(transient_stream_err(&e));
        assert!(transient_stream_err(&err(json!({"message": "Provider returned error", "code": 502}))));
        assert!(transient_stream_err(&err(json!({"message": "Service temporarily unavailable"}))));
        for e in [json!({"message": "No credit", "code": 402}), json!({"message": "Bad key", "type": "authentication_error"}), json!("bad request")] {
            let e = err(e);
            assert!(!transient_stream_err(&e), "{e}");
        }
    }

    /// Answers one request with `body` and says nothing more. Returns the base URL and, once the
    /// client has left, how long it stayed after that.
    fn silent_after(body: &'static str) -> (String, std::thread::JoinHandle<Duration>) {
        use std::io::{Read as _, Write as _};
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/v1", l.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let (mut s, _) = l.accept().unwrap();
            let _ = write!(s, "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\r\n{body}");
            let t = Instant::now();
            while s.read(&mut [0; 4096]).is_ok_and(|n| n > 0) {}
            t.elapsed()
        });
        (url, server)
    }

    #[test]
    fn a_silent_server_holds_up_neither_a_finished_reply_nor_an_interrupt() {
        let mut msgs = vec![json!({"role": "user", "content": [{"type": "text", "text": "hi"}]})];
        let cancel = Arc::new(AtomicBool::new(false));

        let (url, server) = silent_after(OPENAI_HI);
        let r = Api::new(test_cfg(Auth::OpenAI, &url, "m")).send("sys", &json!([]), &mut msgs, &cancel, &mut |_| {}).unwrap();
        assert_eq!(r.content[0]["text"], "hi");
        assert!(server.join().unwrap() < Duration::from_secs(8));

        let (url, server) = silent_after("data: {\"choices\":[{\"delta\":{\"content\":\"ha\"}}]}\n\n");
        let stop = cancel.clone();
        let r = Api::new(test_cfg(Auth::OpenAI, &url, "m")).send("sys", &json!([]), &mut msgs, &cancel, &mut |d| {
            if let Delta::Text(_) = d {
                stop.store(true, Relaxed);
            }
        });
        assert_eq!(r.err().unwrap(), INTERRUPTED);
        assert!(server.join().unwrap() < Duration::from_secs(2), "the connection closes with the interrupt");
    }

    #[test]
    fn reasoning_content_round_trips_and_strips_for_anthropic() {
        let sse = r#"data: {"id":"ds-1","model":"deepseek-reasoner","choices":[{"delta":{"reasoning_content":"step 1. "}}]}
data: {"choices":[{"delta":{"reasoning_content":"step 2."}}]}
data: {"choices":[{"delta":{"content":"answer"},"finish_reason":"stop"}]}
data: {"choices":[],"usage":{"prompt_tokens":100,"completion_tokens":50,"completion_tokens_details":{"reasoning_tokens":30},"prompt_cache_hit_tokens":60,"cache_creation_input_tokens":10,"cost":0.0042}}
data: [DONE]
"#;
        let c = AtomicBool::new(false);
        let (r, text, _) = collect(|on| parse_openai(sse.as_bytes(), &c, on));
        assert_eq!(text, "answer");
        assert_eq!(r.usage.reasoning, 30);
        assert_eq!(r.usage.cache_read, 60);
        assert_eq!(r.usage.cache_write, 10);
        assert_eq!(r.usage.input, 30);
        assert_eq!(r.usage.cost, Some(0.0042));
        assert_eq!(r.content[0], json!({"type": "thinking", "thinking": "step 1. step 2.", "openai_reasoning": true}));

        // 1. Active tool-call turn: reasoning_content IS replayed (required by DeepSeek/Kimi/GLM).
        let mut active_content = r.content.clone();
        active_content.push(json!({"type": "tool_use", "id": "call_1", "name": "read", "input": {"path": "a.rs"}}));
        let active_msgs = vec![
            json!({"role": "user", "content": [{"type": "text", "text": "solve"}]}),
            json!({"role": "assistant", "content": active_content}),
            json!({"role": "user", "content": [{"type": "tool_result", "tool_use_id": "call_1", "content": "ok"}]}),
        ];
        let oa_active = to_openai("sys", &active_msgs);
        assert_eq!(oa_active[2]["reasoning_content"], "step 1. step 2.");

        // 2. Once a new real user turn arrives, prior turn's reasoning_content is STRIPPED,
        //    while reasoning_content in the new active turn is still replayed.
        let mut msgs = vec![
            json!({"role": "user", "content": [{"type": "text", "text": "solve"}]}),
            json!({"role": "assistant", "content": r.content}),
            json!({"role": "user", "content": [{"type": "text", "text": "next"}]}),
        ];
        let oa = to_openai("sys", &msgs);
        assert!(oa[2].get("reasoning_content").is_none());

        let mut multi = msgs.clone();
        multi.push(json!({"role": "assistant", "content": [
            {"type": "thinking", "thinking": "turn 2 reasoning", "openai_reasoning": true},
            {"type": "tool_use", "id": "call_2", "name": "read", "input": {"path": "b.rs"}}
        ]}));
        multi.push(json!({"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": "call_2", "content": "done"}
        ]}));
        let oa_multi = to_openai("sys", &multi);
        assert!(oa_multi[2].get("reasoning_content").is_none());
        assert_eq!(oa_multi[4]["reasoning_content"], "turn 2 reasoning");

        // 3. Stripped when serialized for Anthropic (no signature!).
        let ant_api = Api::new(test_cfg(Auth::Anthropic, "https://api.anthropic.com", "claude-sonnet-4"));
        let body: Value = serde_json::from_str(&ant_api.anthropic_body("sys", &json!([]), &mut msgs, &Mode::Plain, Some(2), false)).unwrap();
        let blocks = body["messages"][1]["content"].as_array().unwrap();
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0]["type"], "text");
    }

    #[test]
    fn is_threaded_active_tracks_anthropic_and_responses_chains() {
        // Anthropic threads: active only when threads is on AND prev is populated.
        let mut ant_cfg = test_cfg(Auth::Anthropic, "https://api.anthropic.com", "claude-sonnet-4");
        ant_cfg.threads = true;
        let mut ant = Api::new(ant_cfg);
        assert!(!ant.is_threaded_active());
        ant.prev = Some("msg_1".into());
        assert!(ant.is_threaded_active());
        ant.reset_thread();
        assert!(!ant.is_threaded_active());
        ant.prev = Some("msg_2".into());
        ant.threads = false;
        assert!(!ant.is_threaded_active());

        // OpenAI Responses API: active only when Responses is enabled AND resp_prev is populated.
        let oa_cfg = test_cfg(Auth::OpenAI, "https://api.openai.com/v1", "gpt-5");
        let mut oa = Api::new(oa_cfg);
        assert!(oa.is_responses_active());
        assert!(!oa.is_threaded_active());
        oa.resp_prev = Some("resp_1".into());
        assert!(oa.is_threaded_active());
        oa.reset_thread();
        assert!(!oa.is_threaded_active());
        oa.resp_prev = Some("resp_2".into());
        oa.responses_disabled = true;
        assert!(!oa.is_threaded_active());

        // OpenAI Chat Completions and Google are never threaded.
        let mut chat = Api::new(test_cfg(Auth::OpenAI, "https://api.openai.com/v1", "gpt-4o"));
        chat.resp_prev = Some("resp_x".into());
        assert!(!chat.is_threaded_active());
        let mut g_cfg = test_cfg(Auth::Google, "https://cloudcode-pa.googleapis.com", "gemini-4-neon-high");
        g_cfg.threads = true;
        let mut google = Api::new(g_cfg);
        google.prev = Some("g_1".into());
        assert!(!google.is_threaded_active());
    }

    #[test]
    fn claude_behind_any_chat_gateway_gets_cache_breakpoints() {
        let msgs = [
            json!({"role": "user", "content": "go"}),
            json!({"role": "assistant", "content": [{"type": "tool_use", "id": "a", "name": "read", "input": {}}]}),
            json!({"role": "user", "content": [{"type": "tool_result", "tool_use_id": "a", "content": "one"}]}),
            json!({"role": "assistant", "content": [
                {"type": "tool_use", "id": "b", "name": "read", "input": {}},
                {"type": "tool_use", "id": "c", "name": "read", "input": {}}
            ]}),
            json!({"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "b", "content": "two"},
                {"type": "tool_result", "tool_use_id": "c", "content": "three"}
            ]}),
        ];
        let marked = |api: &Api| -> Vec<usize> {
            let b: Value = serde_json::from_str(&api.openai_body("sys", &json!([]), &msgs)).unwrap();
            let ms = b["messages"].as_array().unwrap();
            (0..ms.len()).filter(|&i| ms[i]["content"][0]["cache_control"].is_object()).collect()
        };
        let mut api = Api::new(test_cfg(Auth::OpenAI, "https://gateway.example/v1", "anthropic/claude-opus-5.6"));
        // System, the end of the previous round, and the newest result.
        assert_eq!(marked(&api), [0, 3, 6]);
        let other = Api::new(test_cfg(Auth::OpenAI, "https://gateway.example/v1", "gpt-6"));
        assert!(marked(&other).is_empty());

        // A gateway that refuses the markers gets plain messages from then on.
        assert!(rejects_cache_marks("HTTP 400: Unrecognized field: cache_control"));
        assert!(rejects_cache_marks("HTTP 422: messages.0.content: Input should be a valid string"));
        assert!(!rejects_cache_marks("HTTP 400: prompt is too long"));
        api.no_cache_mark_model = Some(api.cfg.model.clone());
        assert!(marked(&api).is_empty());
    }

    #[test]
    fn openai_body_variants_openrouter_cache_and_documents() {
        // OpenAI o3 -> max_completion_tokens, prompt_cache_retention, omit empty tools
        let mut cfg = test_cfg(Auth::OpenAI, "https://api.openai.com/v1", "o3");
        cfg.raw = json!({"cache_retention": "24h"});
        let mut api = Api::new(cfg);
        api.cache_key = "sess-1".into();
        let msgs = vec![json!({"role": "user", "content": [
            {"type": "text", "text": "check this"},
            {"type": "document", "title": "spec.pdf", "source": {"media_type": "application/pdf", "data": "AAA"}}
        ]})];
        let b: Value = serde_json::from_str(&api.openai_body("sys", &json!([]), &msgs)).unwrap();
        assert_eq!(b["max_completion_tokens"], 100);
        assert!(b.get("max_tokens").is_none());
        assert!(b.get("tools").is_none());
        assert_eq!(b["prompt_cache_key"], "sess-1");
        assert_eq!(b["prompt_cache_retention"], "24h");
        assert!(b["messages"][1]["content"].as_str().unwrap().contains("spec.pdf"));

        // OpenRouter Claude -> injects cache_control on system and last user/tool
        let or_api = Api::new(test_cfg(Auth::OpenAI, "https://openrouter.ai/api/v1", "anthropic/claude-sonnet-4"));
        let b2: Value = serde_json::from_str(&or_api.openai_body("sys", &json!([]), &msgs)).unwrap();
        assert_eq!(b2["messages"][0]["content"][0]["cache_control"], json!({"type": "ephemeral"}));
        assert_eq!(b2["messages"][1]["content"][0]["cache_control"], json!({"type": "ephemeral"}));
    }

    #[test]
    fn known_registry_and_cost_estimation() {
        assert_eq!(known_ctx("openrouter:anthropic/claude-sonnet-4-6"), Some(1_000_000));
        assert_eq!(known_ctx("claude-3-5-sonnet-20241022"), Some(200_000));
        assert_eq!(known_ctx("openai:gpt-5"), Some(400_000));
        assert_eq!(known_ctx("gpt-4.1"), Some(1_047_576));
        assert_eq!(known_ctx("openai:o3"), Some(200_000));
        assert_eq!(known_ctx("gemini-2.5-pro"), Some(1_048_576));
        assert_eq!(known_ctx("deepseek-v3"), Some(128_000));
        assert_eq!(known_ctx("grok-4"), Some(256_000));
        assert_eq!(known_ctx("qwen3:32b"), Some(128_000));
        assert_eq!(known_ctx("kimi-k2-thinking"), Some(256_000));
        assert_eq!(known_max_output("claude-3-5-sonnet-20241022"), Some(8_192));
        assert_eq!(known_max_output("claude-opus-4-6"), Some(128_000));

        let u = Usage { input: 1_000_000, cache_read: 1_000_000, cache_write: 0, output: 1_000_000, reasoning: 0, cost: None };
        let c = estimate_cost("openrouter:anthropic/claude-sonnet-4", &u).unwrap();
        assert!((c - 18.30).abs() < 1e-6, "got {c}");
        let u_reported = Usage { cost: Some(0.123), ..u };
        assert_eq!(estimate_cost("unknown-model", &u_reported), Some(0.123));
    }

    #[test]
    fn retry_after_and_model_filters_and_local_hosts() {
        assert_eq!(parse_retry_after_ms(None, Some("0")), Some(1_000));
        assert_eq!(parse_retry_after_ms(None, Some("1.5")), Some(1_500));
        assert_eq!(parse_retry_after_ms(Some("2500"), Some("10")), Some(2_500));
        assert_eq!(parse_retry_after_ms(Some("0"), None), Some(1_000));

        assert!(is_chat_model("gemini-2.5-flash-image"));
        assert!(!is_chat_model("IMAGEN-3.0"));
        assert!(!is_chat_model("dall-e-3"));
        assert!(!is_chat_model("BAAI/bge-reranker-v2"));
        assert!(!is_chat_model("gpt-4o-realtime-preview"));

        assert!(is_local_or_lan("http://10.0.0.5:11434/v1"));
        assert!(is_local_or_lan("http://192.168.1.20:8080/v1"));
        assert!(is_local_or_lan("http://100.64.1.2:8000/v1"));
        assert!(is_local_or_lan("http://172.16.0.1:8080/v1"));
        assert!(is_local_or_lan("http://[::1]:1234/v1"));
        assert!(!is_local_or_lan("http://172.32.0.1:8080/v1"));
        assert!(!is_local_or_lan("https://api.openai.com/v1"));
        assert!(ollama_match("llama3:latest", "llama3"));
        assert_eq!(pct_encode("org/model name"), "org%2Fmodel%20name");
    }

    #[test]
    fn anthropic_usage_ephemeral_breakdown_and_content_filter() {
        let mut u = Usage::default();
        read_usage(&json!({"input_tokens": 10, "cache_creation": {"ephemeral_5m_input_tokens": 100, "ephemeral_1h_input_tokens": 50}, "output_tokens": 5}), &mut u);
        assert_eq!((u.input, u.cache_write, u.output), (10, 150, 5));

        let c = AtomicBool::new(false);
        let sse = "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"content_filter\"}]}\ndata: [DONE]\n";
        let r = parse_openai(sse.as_bytes(), &c, &mut |_| {}).unwrap();
        assert_eq!(r.stop, "refusal");
    }

    #[test]
    fn thread_errors() {
        assert!(thread_error("HTTP 404: thread expired [thread_not_found]"));
        assert!(!thread_error("HTTP 404: model not found"));
        assert_eq!(api_error(r#"{"error":{"message":"m","details":{"error_code":"thread_not_found"}}}"#), "m [thread_not_found]");
    }

    #[test]
    fn content_block_start_uses_index_not_blind_push() {
        let sse = r#"data: {"type":"message_start","message":{"id":"m1","model":"m","usage":{}}}
data: {"type":"content_block_start","index":1,"content_block":{"type":"text","text":""}}
data: {"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"second"}}
data: {"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}
data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"first"}}
data: {"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":2}}
data: {"type":"message_stop"}
"#;
        let c = AtomicBool::new(false);
        let r = parse_anthropic(sse.as_bytes(), &c, &mut |_| {}).unwrap();
        assert_eq!(r.content[0]["text"], "first");
        assert_eq!(r.content[1]["text"], "second");
    }

    #[test]
    fn openai_auto_downgrades_stream_options_and_reasoning_effort_and_retries_pre_output_sse() {
        use std::io::{Read as _, Write as _};
        use std::net::TcpListener;
        use std::sync::Mutex;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen_bodies: Arc<Mutex<Vec<Value>>> = Arc::default();
        let seen_clone = seen_bodies.clone();
        std::thread::spawn(move || {
            for step in 0..4 {
                let Ok((mut s, _)) = listener.accept() else { break };
                let mut raw = Vec::new();
                let mut buf = [0u8; 4096];
                let mut header_end = None;
                let mut content_len = 0usize;
                loop {
                    let n = s.read(&mut buf).unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    raw.extend_from_slice(&buf[..n]);
                    if header_end.is_none() {
                        if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                            header_end = Some(pos + 4);
                            let head = String::from_utf8_lossy(&raw[..pos]);
                            for line in head.lines() {
                                if let Some((k, v)) = line.split_once(':') {
                                    if k.eq_ignore_ascii_case("content-length") {
                                        content_len = v.trim().parse().unwrap_or(0);
                                    }
                                }
                            }
                        }
                    }
                    if let Some(he) = header_end {
                        if raw.len() >= he + content_len {
                            break;
                        }
                    }
                }
                if let Some(he) = header_end {
                    if let Ok(v) = serde_json::from_slice::<Value>(&raw[he..he + content_len]) {
                        seen_clone.lock().unwrap().push(v);
                    }
                }
                let (status, ctype, body) = match step {
                    0 => ("400 Bad Request", "application/json", r#"{"error":{"message":"unknown parameter stream_options"}}"#),
                    1 => ("400 Bad Request", "application/json", r#"{"error":{"message":"reasoning_effort is not supported"}}"#),
                    2 => ("200 OK", "text/event-stream", "data: {\"error\":{\"message\":\"overloaded_error\"}}\n\n"),
                    _ => ("200 OK", "text/event-stream", "data: {\"id\":\"ok1\",\"model\":\"m\",\"choices\":[{\"delta\":{\"content\":\"done\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n"),
                };
                let resp = format!("HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                let _ = s.write_all(resp.as_bytes());
            }
        });

        let mut cfg = test_cfg(Auth::OpenAI, &format!("http://127.0.0.1:{port}/v1"), "m");
        cfg.effort = Some("high".into());
        let mut api = Api::new(cfg);
        let mut msgs = vec![json!({"role": "user", "content": [{"type": "text", "text": "hi"}]})];
        let cancel = Arc::new(AtomicBool::new(false));
        let reply = api.send("sys", &json!([]), &mut msgs, &cancel, &mut |_| {}).unwrap();
        assert_eq!(reply.content[0]["text"], "done");
        let bodies = seen_bodies.lock().unwrap();
        assert_eq!(bodies.len(), 4);
        assert!(bodies[0].get("stream_options").is_some());
        assert!(bodies[1].get("stream_options").is_none());
        assert!(bodies[1].get("reasoning_effort").is_some());
        assert!(bodies[2].get("reasoning_effort").is_none());
        assert!(api.no_stream_options);
        assert_eq!(api.no_reasoning_model.as_deref(), Some("m"));
    }

    #[test]
    fn local_ctx_handles_llamacpp_total_slots() {
        use std::io::{Read as _, Write as _};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for _ in 0..3 {
                let Ok((mut s, _)) = listener.accept() else { break };
                let mut buf = [0u8; 1024];
                let n = s.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let resp = if req.starts_with("GET /props ") {
                    let body = r#"{"default_generation_settings":{"n_ctx":32768},"total_slots":4}"#;
                    format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len())
                } else {
                    "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".into()
                };
                let _ = s.write_all(resp.as_bytes());
            }
        });
        let api = Api::new(test_cfg(Auth::OpenAI, &format!("http://127.0.0.1:{port}/v1"), "local-m"));
        assert_eq!(api.local_ctx("local-m"), Some(8192));
    }

    #[test]
    fn anthropic_show_thinking_rejection_is_per_model_not_global() {
        use std::io::{Read as _, Write as _};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for step in 0..2 {
                let Ok((mut s, _)) = listener.accept() else { break };
                // Drain the request before closing to avoid a TCP reset on Windows.
                use std::io::{BufRead, BufReader};
                let mut reader = BufReader::new(&s);
                let mut len = 0usize;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap() == 0 || line.trim().is_empty() {
                        break;
                    }
                    if let Some(n) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        len = n.trim().parse().unwrap();
                    }
                }
                reader.read_exact(&mut vec![0; len]).unwrap();
                let (status, ctype, body) = if step == 0 {
                    ("400 Bad Request", "application/json", r#"{"error":{"message":"thinking display not supported"}}"#)
                } else {
                    ("200 OK", "text/event-stream", "data: {\"type\":\"message_start\",\"message\":{\"id\":\"m1\",\"model\":\"claude-opus-4-6\",\"usage\":{}}}\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"ok\"}}\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{}}\ndata: {\"type\":\"message_stop\"}\n")
                };
                let resp = format!("HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                let _ = s.write_all(resp.as_bytes());
            }
        });
        let cfg = test_cfg(Auth::Anthropic, &format!("http://127.0.0.1:{port}"), "claude-opus-4-6");
        let mut api = Api::new(cfg);
        let mut msgs = vec![json!({"role": "user", "content": [{"type": "text", "text": "hi"}]})];
        let cancel = Arc::new(AtomicBool::new(false));
        let r = api.send("sys", &json!([]), &mut msgs, &cancel, &mut |_| {}).unwrap();
        assert_eq!(r.content[0]["text"], "ok");
        assert!(api.cfg.show_thinking);
        assert_eq!(api.no_thinking_model.as_deref(), Some("claude-opus-4-6"));
    }

    #[test]
    fn read_openai_usage_preserves_cache_across_partial_chunks() {
        let mut u = Usage::default();
        read_openai_usage(
            &json!({
                "prompt_tokens": 100,
                "prompt_tokens_details": {"cached_tokens": 60},
                "cache_creation_input_tokens": 15
            }),
            &mut u,
        );
        assert_eq!((u.input, u.cache_read, u.cache_write), (25, 60, 15));

        // Partial chunk with only completion_tokens and cost must NOT zero out cache_read/cache_write.
        read_openai_usage(&json!({"completion_tokens": 42, "cost": 0.005}), &mut u);
        assert_eq!((u.input, u.cache_read, u.cache_write, u.output, u.cost), (25, 60, 15, 42, Some(0.005)));

        // Subsequent chunk repeating prompt_tokens without cache details still subtracts preserved cache counts.
        read_openai_usage(&json!({"prompt_tokens": 100, "completion_tokens": 50}), &mut u);
        assert_eq!((u.input, u.cache_read, u.cache_write, u.output), (25, 60, 15, 50));

        // End-to-end SSE with split usage chunks preserves cache stats.
        let sse = concat!(
            "data: {\"id\":\"c1\",\"model\":\"m\",\"choices\":[{\"delta\":{\"content\":\"hi\"}}],\"usage\":{\"prompt_tokens\":200,\"prompt_tokens_details\":{\"cached_tokens\":120,\"cache_write_tokens\":30}}}\n",
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":200,\"completion_tokens\":17}}\n",
            "data: [DONE]\n"
        );
        let c = AtomicBool::new(false);
        let r = parse_openai(sse.as_bytes(), &c, &mut |_| {}).unwrap();
        assert_eq!((r.usage.input, r.usage.cache_read, r.usage.cache_write, r.usage.output), (50, 120, 30, 17));
    }

    #[test]
    fn responses_activation_matrix() {
        // Auto on api.openai.com activates for Responses-native reasoning/next-gen models.
        for model in ["gpt-5", "gpt-5-mini", "gpt-5.2-codex", "o3", "o3-mini", "o4-mini", "codex-mini-latest", "openai:gpt-5"] {
            let api = Api::new(test_cfg(Auth::OpenAI, "https://api.openai.com/v1", model));
            assert!(api.is_responses_active(), "expected responses active for {model}");
        }
        // Auto on api.openai.com stays on completions for legacy chat models.
        for model in ["gpt-4o", "gpt-4.1", "gpt-4o-mini"] {
            let api = Api::new(test_cfg(Auth::OpenAI, "https://api.openai.com/v1", model));
            assert!(!api.is_responses_active(), "expected completions for {model}");
        }
        // Auto on third-party endpoints stays on completions.
        let or_api = Api::new(test_cfg(Auth::OpenAI, "https://openrouter.ai/api/v1", "openai/gpt-5"));
        assert!(!or_api.is_responses_active());

        // Explicit wire = "responses" enables Responses on custom OpenAI endpoints.
        let mut forced = test_cfg(Auth::OpenAI, "http://127.0.0.1:8080/v1", "local-model");
        forced.raw = json!({"wire": "responses"});
        let api_forced = Api::new(forced);
        assert!(api_forced.is_responses_active());

        // Explicit wire = "completions" disables Responses even on api.openai.com + gpt-5.
        let mut comp = test_cfg(Auth::OpenAI, "https://api.openai.com/v1", "gpt-5");
        comp.raw = json!({"wire": "completions"});
        assert!(!Api::new(comp).is_responses_active());

        // Non-OpenAI auth never uses Responses even if wire = "responses".
        let mut ant = test_cfg(Auth::Anthropic, "https://api.anthropic.com", "claude-sonnet-4");
        ant.raw = json!({"wire": "responses"});
        assert!(!Api::new(ant).is_responses_active());
    }

    #[test]
    fn responses_body_full_delta_replay_and_anthropic_strip() {
        let mut cfg = test_cfg(Auth::OpenAI, "https://api.openai.com/v1", "gpt-5");
        cfg.raw = json!({"wire": "responses", "cache_retention": "24h"});
        cfg.effort = Some("xhigh".into());
        cfg.max_tokens = 8192;
        let mut api = Api::new(cfg);
        api.cache_key = "sess-resp".into();

        let tools = json!([{
            "name": "read",
            "description": "Read a file",
            "input_schema": {"type": "object", "properties": {"path": {"type": "string"}}, "required": ["path"]}
        }]);
        let reasoning_item = json!({
            "id": "rs_01",
            "type": "reasoning",
            "summary": [{"type": "summary_text", "text": "Inspect main.rs"}],
            "encrypted_content": "gAAAA_encrypted_blob"
        });
        let mut msgs = vec![
            json!({"role": "user", "content": [
                {"type": "text", "text": "check screenshot"},
                {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "iVBOR"}}
            ]}),
            json!({"role": "assistant", "content": [
                {"type": "thinking", "thinking": "Inspect main.rs", "openai_item": reasoning_item.clone()},
                {"type": "text", "text": "Reading file."},
                {"type": "tool_use", "id": "call_1", "name": "read", "input": {"path": "src/main.rs"}}
            ]}),
            json!({"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "call_1", "content": "fn main() {}"}
            ]}),
        ];

        // 1. Full turn (no previous_response_id): replays encrypted reasoning item, text, function_call, function_call_output.
        let full: Value = serde_json::from_str(&api.responses_body("sys prompt", &tools, &msgs)).unwrap();
        assert_eq!(full["model"], "gpt-5");
        assert_eq!(full["instructions"], "sys prompt");
        assert_eq!(full["stream"], true);
        assert_eq!(full["store"], true);
        assert_eq!(full["include"], json!(["reasoning.encrypted_content"]));
        assert_eq!(full["max_output_tokens"], 8192);
        assert_eq!(full["prompt_cache_key"], "sess-resp");
        assert_eq!(full["prompt_cache_retention"], "24h");
        assert_eq!(full["reasoning"], json!({"effort": "high", "summary": "auto"}));
        assert!(full.get("previous_response_id").is_none());
        assert_eq!(full["tools"][0], json!({
            "strict": false,
            "type": "function",
            "name": "read",
            "description": "Read a file",
            "parameters": {"type": "object", "properties": {"path": {"type": "string"}}, "required": ["path"]}
        }));
        let inp = full["input"].as_array().unwrap();
        assert_eq!(inp.len(), 5);
        assert_eq!(inp[0]["role"], "user");
        assert_eq!(inp[0]["content"][0], json!({"type": "input_text", "text": "check screenshot"}));
        assert_eq!(inp[0]["content"][1], json!({"type": "input_image", "image_url": "data:image/png;base64,iVBOR"}));
        assert_eq!(inp[1], reasoning_item);
        assert_eq!(inp[2]["role"], "assistant");
        assert_eq!(inp[2]["content"][0], json!({"type": "output_text", "text": "Reading file."}));
        assert_eq!(inp[3], json!({"type": "function_call", "call_id": "call_1", "name": "read", "arguments": "{\"path\":\"src/main.rs\"}"}));
        assert_eq!(inp[4], json!({"type": "function_call_output", "call_id": "call_1", "output": "fn main() {}"}));

        // 2. Delta turn with previous_response_id: sends ONLY msgs[2..] (the new tool_result).
        api.resp_prev = Some("resp_prev_1".into());
        api.resp_sent = 2;
        api.cfg.show_thinking = false;
        let delta: Value = serde_json::from_str(&api.responses_body("sys prompt", &json!([]), &msgs)).unwrap();
        assert_eq!(delta["previous_response_id"], "resp_prev_1");
        assert!(delta.get("tools").is_none());
        assert_eq!(delta["reasoning"], json!({"effort": "high"}));
        let delta_inp = delta["input"].as_array().unwrap();
        assert_eq!(delta_inp.len(), 1);
        assert_eq!(delta_inp[0], json!({"type": "function_call_output", "call_id": "call_1", "output": "fn main() {}"}));

        // 3. reset_thread() clears resp_prev and resp_sent so next request sends full history again.
        api.reset_thread();
        let after_reset: Value = serde_json::from_str(&api.responses_body("sys prompt", &json!([]), &msgs)).unwrap();
        assert!(after_reset.get("previous_response_id").is_none());
        assert_eq!(after_reset["input"].as_array().unwrap().len(), 5);

        // 4. Anthropic serialization strips openai_item (and openai_reasoning) thinking blocks while keeping Anthropic signed thinking.
        msgs[1]["content"].as_array_mut().unwrap().insert(0, json!({"type": "thinking", "thinking": "claude thought", "signature": "sig_ok"}));
        let ant_api = Api::new(test_cfg(Auth::Anthropic, "https://api.anthropic.com", "claude-sonnet-4"));
        let ant_body: Value = serde_json::from_str(&ant_api.anthropic_body("sys", &json!([]), &mut msgs, &Mode::Plain, Some(2), false)).unwrap();
        let asst_blocks = ant_body["messages"][1]["content"].as_array().unwrap();
        assert_eq!(asst_blocks.len(), 3);
        assert_eq!(asst_blocks[0]["signature"], "sig_ok");
        assert!(asst_blocks.iter().all(|b| b.get("openai_item").is_none()));
    }

    #[test]
    fn parse_responses_streams_reasoning_text_eager_tools_and_usage() {
        let sse = concat!(
            "event: response.created\n",
            "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_42\",\"model\":\"gpt-5-2025-08-07\",\"status\":\"in_progress\"}}\n\n",
            "event: response.output_item.added\n",
            "data: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"id\":\"rs_1\",\"type\":\"reasoning\",\"summary\":[]}}\n\n",
            "event: response.reasoning_summary_text.delta\n",
            "data: {\"type\":\"response.reasoning_summary_text.delta\",\"output_index\":0,\"summary_index\":0,\"delta\":\"First \"}\n\n",
            "event: response.reasoning_summary_text.delta\n",
            "data: {\"type\":\"response.reasoning_summary_text.delta\",\"output_index\":0,\"summary_index\":0,\"delta\":\"thought.\"}\n\n",
            "event: response.output_item.done\n",
            "data: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"id\":\"rs_1\",\"type\":\"reasoning\",\"summary\":[{\"type\":\"summary_text\",\"text\":\"First thought.\"}],\"encrypted_content\":\"enc_xyz\"}}\n\n",
            "event: response.output_item.added\n",
            "data: {\"type\":\"response.output_item.added\",\"output_index\":1,\"item\":{\"id\":\"msg_1\",\"type\":\"message\",\"role\":\"assistant\",\"content\":[]}}\n\n",
            "event: response.output_text.delta\n",
            "data: {\"type\":\"response.output_text.delta\",\"output_index\":1,\"content_index\":0,\"delta\":\"Checking \"}\n\n",
            "event: response.output_text.delta\n",
            "data: {\"type\":\"response.output_text.delta\",\"output_index\":1,\"content_index\":0,\"delta\":\"now.\"}\n\n",
            "event: response.output_item.done\n",
            "data: {\"type\":\"response.output_item.done\",\"output_index\":1,\"item\":{\"id\":\"msg_1\",\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"Checking now.\"}]}}\n\n",
            "event: response.output_item.added\n",
            "data: {\"type\":\"response.output_item.added\",\"output_index\":2,\"item\":{\"id\":\"fc_1\",\"type\":\"function_call\",\"call_id\":\"call_abc\",\"name\":\"read\",\"arguments\":\"\"}}\n\n",
            "event: response.function_call_arguments.delta\n",
            "data: {\"type\":\"response.function_call_arguments.delta\",\"output_index\":2,\"delta\":\"{\\\"path\\\":\"}\n\n",
            "event: response.function_call_arguments.delta\n",
            "data: {\"type\":\"response.function_call_arguments.delta\",\"output_index\":2,\"delta\":\"\\\"a.rs\\\"}\"}\n\n",
            "event: response.output_item.done\n",
            "data: {\"type\":\"response.output_item.done\",\"output_index\":2,\"item\":{\"id\":\"fc_1\",\"type\":\"function_call\",\"call_id\":\"call_abc\",\"name\":\"read\",\"arguments\":\"{\\\"path\\\":\\\"a.rs\\\"}\"}}\n\n",
            "event: response.completed\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_42\",\"model\":\"gpt-5-2025-08-07\",\"status\":\"completed\",\"usage\":{\"input_tokens\":1000,\"input_tokens_details\":{\"cached_tokens\":800},\"output_tokens\":150,\"output_tokens_details\":{\"reasoning_tokens\":90}}}}\n\n"
        );

        let c = AtomicBool::new(false);
        let (mut think_starts, mut think_text, mut text_starts, mut text) = (0usize, String::new(), 0usize, String::new());
        let (mut tools_seen, mut ready_blocks): (Vec<String>, Vec<Value>) = (vec![], vec![]);
        let r = parse_responses(sse.as_bytes(), &c, &mut |d| match d {
            Delta::Thinking => think_starts += 1,
            Delta::ThinkingText(t) => think_text.push_str(&t),
            Delta::TextStart => text_starts += 1,
            Delta::Text(t) => text.push_str(&t),
            Delta::Tool(n) => tools_seen.push(n),
            Delta::ToolReady(b) => ready_blocks.push(b),
            _ => {}
        })
        .unwrap();

        assert_eq!((r.id.as_str(), r.model.as_str(), r.stop.as_str()), ("resp_42", "gpt-5-2025-08-07", "tool_use"));
        assert_eq!((think_starts, text_starts), (1, 1));
        assert_eq!(think_text, "First thought.");
        assert_eq!(text, "Checking now.");
        assert_eq!(tools_seen, vec!["read"]);
        assert_eq!(ready_blocks.len(), 1);
        assert_eq!(ready_blocks[0], json!({"type": "tool_use", "id": "call_abc", "name": "read", "input": {"path": "a.rs"}}));

        assert_eq!(r.content.len(), 3);
        assert_eq!(r.content[0]["type"], "thinking");
        assert_eq!(r.content[0]["thinking"], "First thought.");
        assert_eq!(r.content[0]["openai_item"]["encrypted_content"], "enc_xyz");
        assert_eq!(r.content[1], json!({"type": "text", "text": "Checking now."}));
        assert_eq!(r.content[2], ready_blocks[0]);

        assert_eq!((r.usage.input, r.usage.cache_read, r.usage.output, r.usage.reasoning), (200, 800, 150, 90));
        assert_eq!(r.usage.prompt(), 1000);
    }

    #[test]
    fn parse_responses_incomplete_failed_and_truncated_eof() {
        let c = AtomicBool::new(false);

        // response.incomplete (max_output_tokens) -> stop == "max_tokens"
        let incomplete_sse = concat!(
            "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_inc\",\"model\":\"gpt-5\"}}\n",
            "data: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"type\":\"message\",\"role\":\"assistant\",\"content\":[]}}\n",
            "data: {\"type\":\"response.output_text.delta\",\"output_index\":0,\"delta\":\"partial\"}\n",
            "data: {\"type\":\"response.incomplete\",\"response\":{\"id\":\"resp_inc\",\"status\":\"incomplete\",\"incomplete_details\":{\"reason\":\"max_output_tokens\"},\"usage\":{\"input_tokens\":10,\"output_tokens\":100}}}\n"
        );
        let r = parse_responses(incomplete_sse.as_bytes(), &c, &mut |_| {}).unwrap();
        assert_eq!(r.stop, "max_tokens");
        assert_eq!(r.content[0]["text"], "partial");

        // response.incomplete (content_filter) -> stop == "refusal"
        let filter_sse = "data: {\"type\":\"response.incomplete\",\"response\":{\"id\":\"resp_f\",\"status\":\"incomplete\",\"incomplete_details\":{\"reason\":\"content_filter\"}}}\n";
        let rf = parse_responses(filter_sse.as_bytes(), &c, &mut |_| {}).unwrap();
        assert_eq!(rf.stop, "refusal");

        // response.failed -> transient retryable error when server_error
        let failed_sse = "data: {\"type\":\"response.failed\",\"response\":{\"error\":{\"code\":\"server_error\",\"message\":\"backend overloaded\"}}}\n";
        let err = parse_responses(failed_sse.as_bytes(), &c, &mut |_| {}).err().unwrap();
        assert!(err.starts_with("stream error:") && err.contains("server_error"), "{err}");
        assert!(transient_stream_err(&err), "expected retryable stream error: {err}");

        // error event -> clear error
        let err_ev = "event: error\ndata: {\"type\":\"error\",\"code\":\"rate_limit_exceeded\",\"message\":\"slow down\"}\n";
        let err2 = parse_responses(err_ev.as_bytes(), &c, &mut |_| {}).err().unwrap();
        assert!(err2.contains("slow down") && transient_stream_err(&err2), "{err2}");

        // Truncated EOF (no response.completed / response.incomplete) -> truncated SSE error
        let trunc = concat!(
            "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_t\",\"model\":\"gpt-5\"}}\n",
            "data: {\"type\":\"response.output_text.delta\",\"output_index\":0,\"delta\":\"half\"}\n"
        );
        let err3 = parse_responses(trunc.as_bytes(), &c, &mut |_| {}).err().unwrap();
        assert!(err3.contains("truncated SSE"), "{err3}");
    }

    #[test]
    fn responses_live_server_continuation_recovery_and_fallback() {
        use std::io::{Read as _, Write as _};
        use std::net::TcpListener;
        use std::sync::Mutex;

        fn read_http_req(s: &mut std::net::TcpStream) -> (String, Value) {
            let mut raw = Vec::new();
            let mut buf = [0u8; 4096];
            let mut header_end = None;
            let mut content_len = 0usize;
            loop {
                let n = s.read(&mut buf).unwrap_or(0);
                if n == 0 {
                    break;
                }
                raw.extend_from_slice(&buf[..n]);
                if header_end.is_none() {
                    if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                        header_end = Some(pos + 4);
                        let head = String::from_utf8_lossy(&raw[..pos]);
                        for line in head.lines() {
                            if let Some((k, v)) = line.split_once(':') {
                                if k.eq_ignore_ascii_case("content-length") {
                                    content_len = v.trim().parse().unwrap_or(0);
                                }
                            }
                        }
                    }
                }
                if let Some(he) = header_end {
                    if raw.len() >= he + content_len {
                        break;
                    }
                }
            }
            let head = header_end.map_or("", |he| std::str::from_utf8(&raw[..he]).unwrap_or(""));
            let path = head.lines().next().and_then(|l| l.split_whitespace().nth(1)).unwrap_or("").to_string();
            let body = header_end
                .and_then(|he| serde_json::from_slice::<Value>(&raw[he..he + content_len]).ok())
                .unwrap_or(Value::Null);
            (path, body)
        }

        // --- Server 1: /v1/responses turn 1 -> previous_response_id turn 2 -> mid-session prev_id 404 recovery ---
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen: Arc<Mutex<Vec<(String, Value)>>> = Arc::default();
        let seen_c = seen.clone();
        std::thread::spawn(move || {
            let mut socket = None;
            for step in 0..4 {
                let mut s = socket.take().unwrap_or_else(|| listener.accept().unwrap().0);
                s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                let req = read_http_req(&mut s);
                assert_eq!(req.0, "/v1/responses");
                seen_c.lock().unwrap().push(req);
                let (status, ctype, body) = match step {
                    0 => (
                        "200 OK",
                        "text/event-stream",
                        concat!(
                            "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_1\",\"model\":\"gpt-5\"}}\n\n",
                            "data: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"id\":\"rs_1\",\"type\":\"reasoning\",\"summary\":[]}}\n\n",
                            "data: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"id\":\"rs_1\",\"type\":\"reasoning\",\"summary\":[{\"type\":\"summary_text\",\"text\":\"plan\"}],\"encrypted_content\":\"enc_1\"}}\n\n",
                            "data: {\"type\":\"response.output_item.added\",\"output_index\":1,\"item\":{\"id\":\"fc_1\",\"type\":\"function_call\",\"call_id\":\"c1\",\"name\":\"read\",\"arguments\":\"\"}}\n\n",
                            "data: {\"type\":\"response.output_item.done\",\"output_index\":1,\"item\":{\"id\":\"fc_1\",\"type\":\"function_call\",\"call_id\":\"c1\",\"name\":\"read\",\"arguments\":\"{\\\"path\\\":\\\"x\\\"}\"}}\n\n",
                            "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_1\",\"model\":\"gpt-5\",\"usage\":{\"input_tokens\":50,\"output_tokens\":20}}}\n\n"
                        ),
                    ),
                    1 => (
                        "200 OK",
                        "text/event-stream",
                        concat!(
                            "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_2\",\"model\":\"gpt-5\"}}\n\n",
                            "data: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"id\":\"m2\",\"type\":\"message\",\"role\":\"assistant\",\"content\":[]}}\n\n",
                            "data: {\"type\":\"response.output_text.delta\",\"output_index\":0,\"delta\":\"fixed\"}\n\n",
                            "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_2\",\"model\":\"gpt-5\",\"usage\":{\"input_tokens\":80,\"input_tokens_details\":{\"cached_tokens\":60},\"output_tokens\":10}}}\n\n"
                        ),
                    ),
                    // Turn 3 first attempt: previous_response_id expired -> 404
                    2 => ("404 Not Found", "application/json", r#"{"error":{"message":"Previous response with id 'resp_2' not found"}}"#),
                    // Turn 3 retry: full history on /v1/responses -> 200 OK
                    _ => (
                        "200 OK",
                        "text/event-stream",
                        concat!(
                            "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_3\",\"model\":\"gpt-5\"}}\n\n",
                            "data: {\"type\":\"response.output_text.delta\",\"output_index\":0,\"delta\":\"recovered\"}\n\n",
                            "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_3\",\"model\":\"gpt-5\",\"usage\":{\"input_tokens\":100,\"output_tokens\":5}}}\n\n"
                        ),
                    ),
                };
                let resp = format!("HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\n\r\n{body}", body.len());
                s.write_all(resp.as_bytes()).unwrap();
                // Require the tool result on this socket, then drop it without Connection: close.
                if step == 0 { socket = Some(s); }
            }
        });

        let mut cfg = test_cfg(Auth::OpenAI, &format!("http://127.0.0.1:{port}/v1"), "gpt-5");
        cfg.raw = json!({"wire": "responses"});
        let mut api = Api::new(cfg);
        assert!(api.is_responses_active());
        let cancel = Arc::new(AtomicBool::new(false));

        // Turn 1
        let mut msgs = vec![json!({"role": "user", "content": [{"type": "text", "text": "go"}]})];
        let r1 = api.send("sys", &json!([]), &mut msgs, &cancel, &mut |_| {}).unwrap();
        assert_eq!(r1.id, "resp_1");
        assert_eq!(r1.stop, "tool_use");
        assert_eq!(api.resp_prev.as_deref(), Some("resp_1"));
        assert_eq!(api.resp_sent, 2);

        // Turn 2: push assistant reply + tool_result -> continuation sends ONLY function_call_output!
        msgs.push(json!({"role": "assistant", "content": r1.content}));
        msgs.push(json!({"role": "user", "content": [{"type": "tool_result", "tool_use_id": "c1", "content": "ok"}]}));
        let r2 = api.send("sys", &json!([]), &mut msgs, &cancel, &mut |_| {}).unwrap();
        assert_eq!(r2.id, "resp_2");
        assert_eq!(r2.content[0]["text"], "fixed");
        assert_eq!(api.resp_prev.as_deref(), Some("resp_2"));

        // Turn 3: previous_response_id 404 triggers full-history replay on /v1/responses (NOT fallback to completions!)
        msgs.push(json!({"role": "assistant", "content": r2.content}));
        msgs.push(json!({"role": "user", "content": [{"type": "text", "text": "more"}]}));
        let r3 = api.send("sys", &json!([]), &mut msgs, &cancel, &mut |_| {}).unwrap();
        assert_eq!(r3.id, "resp_3");
        assert_eq!(r3.content[0]["text"], "recovered");
        assert!(api.is_responses_active());

        let log = seen.lock().unwrap();
        assert_eq!(log.len(), 4);
        assert_eq!(log[0].0, "/v1/responses");
        assert!(log[0].1.get("previous_response_id").is_none());
        assert_eq!(log[1].0, "/v1/responses");
        assert_eq!(log[1].1["previous_response_id"], "resp_1");
        assert_eq!(log[1].1["input"].as_array().unwrap().len(), 1);
        assert_eq!(log[1].1["input"][0]["type"], "function_call_output");
        assert_eq!(log[2].0, "/v1/responses");
        assert_eq!(log[2].1["previous_response_id"], "resp_2");
        assert_eq!(log[3].0, "/v1/responses");
        assert!(log[3].1.get("previous_response_id").is_none());
        // Full history replay includes the encrypted reasoning item from turn 1!
        assert!(log[3].1["input"].as_array().unwrap().iter().any(|it| it["encrypted_content"] == "enc_1"));

        // --- Server 2: /v1/responses returns 404 -> automatic fallback to /v1/chat/completions ---
        let l2 = TcpListener::bind("127.0.0.1:0").unwrap();
        let port2 = l2.local_addr().unwrap().port();
        let paths2: Arc<Mutex<Vec<String>>> = Arc::default();
        let paths2_c = paths2.clone();
        std::thread::spawn(move || {
            for step in 0..3 {
                let Ok((mut s, _)) = l2.accept() else { break };
                let (path, _) = read_http_req(&mut s);
                paths2_c.lock().unwrap().push(path);
                let (status, ctype, body) = match step {
                    0 => ("404 Not Found", "application/json", r#"{"error":{"message":"404 page not found"}}"#),
                    _ => (
                        "200 OK",
                        "text/event-stream",
                        "data: {\"id\":\"cmpl_1\",\"model\":\"m\",\"choices\":[{\"delta\":{\"content\":\"fallback_ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
                    ),
                };
                let resp = format!("HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                let _ = s.write_all(resp.as_bytes());
            }
        });

        let mut cfg2 = test_cfg(Auth::OpenAI, &format!("http://127.0.0.1:{port2}/v1"), "m");
        cfg2.raw = json!({"wire": "responses"});
        let mut api2 = Api::new(cfg2);
        assert!(api2.is_responses_active());
        let mut msgs2 = vec![json!({"role": "user", "content": [{"type": "text", "text": "hi"}]})];
        let rf1 = api2.send("sys", &json!([]), &mut msgs2, &cancel, &mut |_| {}).unwrap();
        assert_eq!(rf1.content[0]["text"], "fallback_ok");
        assert!(!api2.is_responses_active());
        assert!(api2.responses_disabled);

        // Subsequent request skips /v1/responses and goes straight to /v1/chat/completions.
        let rf2 = api2.send("sys", &json!([]), &mut msgs2, &cancel, &mut |_| {}).unwrap();
        assert_eq!(rf2.content[0]["text"], "fallback_ok");
        assert_eq!(*paths2.lock().unwrap(), vec!["/v1/responses", "/v1/chat/completions", "/v1/chat/completions"]);

        // --- Server 3: summary 400 downgrade + pre-output response.failed retry ---
        let l3 = TcpListener::bind("127.0.0.1:0").unwrap();
        let port3 = l3.local_addr().unwrap().port();
        let seen3: Arc<Mutex<Vec<Value>>> = Arc::default();
        let seen3_c = seen3.clone();
        std::thread::spawn(move || {
            for step in 0..3 {
                let Ok((mut s, _)) = l3.accept() else { break };
                let (_, body) = read_http_req(&mut s);
                seen3_c.lock().unwrap().push(body);
                let (status, ctype, resp_body) = match step {
                    0 => ("400 Bad Request", "application/json", r#"{"error":{"message":"Your organization must be verified to generate reasoning summaries"}}"#),
                    1 => ("200 OK", "text/event-stream", "data: {\"type\":\"response.failed\",\"response\":{\"error\":{\"message\":\"upstream stream failed\"}}}\n\n"),
                    _ => (
                        "200 OK",
                        "text/event-stream",
                        "data: {\"type\":\"response.output_text.delta\",\"output_index\":0,\"delta\":\"retried_ok\"}\n\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_ok\",\"model\":\"gpt-5\"}}\n\n",
                    ),
                };
                let resp = format!("HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}", resp_body.len());
                let _ = s.write_all(resp.as_bytes());
            }
        });

        let mut cfg3 = test_cfg(Auth::OpenAI, &format!("http://127.0.0.1:{port3}/v1"), "gpt-5");
        cfg3.raw = json!({"wire": "responses"});
        cfg3.effort = Some("high".into());
        let mut api3 = Api::new(cfg3);
        let r_retry = api3.send("sys", &json!([]), &mut msgs2, &cancel, &mut |_| {}).unwrap();
        assert_eq!(r_retry.content[0]["text"], "retried_ok");
        assert!(api3.is_responses_active());
        let b3 = seen3.lock().unwrap();
        assert_eq!(b3.len(), 3);
        assert_eq!(b3[0]["reasoning"], json!({"effort": "high", "summary": "auto"}));
        assert_eq!(b3[1]["reasoning"], json!({"effort": "high"}));

        // --- Server 4: /v1/responses returns HTTP 400 unsupported -> fallback to /v1/chat/completions ---
        let l4 = TcpListener::bind("127.0.0.1:0").unwrap();
        let port4 = l4.local_addr().unwrap().port();
        let paths4: Arc<Mutex<Vec<String>>> = Arc::default();
        let paths4_c = paths4.clone();
        std::thread::spawn(move || {
            for step in 0..2 {
                let Ok((mut s, _)) = l4.accept() else { break };
                let (path, _) = read_http_req(&mut s);
                paths4_c.lock().unwrap().push(path);
                let (status, ctype, body) = if step == 0 {
                    ("400 Bad Request", "application/json", r#"{"error":{"message":"The responses API is not supported on this proxy; use chat/completions"}}"#)
                } else {
                    ("200 OK", "text/event-stream", "data: {\"id\":\"cmpl_4\",\"model\":\"m\",\"choices\":[{\"delta\":{\"content\":\"fb400\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n")
                };
                let resp = format!("HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                let _ = s.write_all(resp.as_bytes());
            }
        });
        let mut cfg4 = test_cfg(Auth::OpenAI, &format!("http://127.0.0.1:{port4}/v1"), "m");
        cfg4.raw = json!({"wire": "responses"});
        let mut api4 = Api::new(cfg4);
        let rf4 = api4.send("sys", &json!([]), &mut msgs2, &cancel, &mut |_| {}).unwrap();
        assert_eq!(rf4.content[0]["text"], "fb400");
        assert!(!api4.is_responses_active());
        assert_eq!(*paths4.lock().unwrap(), vec!["/v1/responses", "/v1/chat/completions"]);
    }

    #[test]
    fn responses_backfill_encrypted_content_incomplete_tool_skip_and_host_gate() {
        let c = AtomicBool::new(false);

        // 1. Backfill reasoning encrypted_content when output_item.done omitted it but response.completed includes it.
        let sse_enc = concat!(
            "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_enc\",\"model\":\"gpt-5\"}}\n\n",
            "data: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"id\":\"rs_1\",\"type\":\"reasoning\",\"summary\":[]}}\n\n",
            "data: {\"type\":\"response.reasoning_summary_text.delta\",\"output_index\":0,\"delta\":\"Thinking...\"}\n\n",
            "data: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"id\":\"rs_1\",\"type\":\"reasoning\",\"summary\":[{\"type\":\"summary_text\",\"text\":\"Thinking...\"}]}}\n\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_enc\",\"model\":\"gpt-5\",\"output\":[{\"id\":\"rs_1\",\"type\":\"reasoning\",\"summary\":[{\"type\":\"summary_text\",\"text\":\"Thinking...\"}],\"encrypted_content\":\"enc_from_completed\"}]}}\n\n"
        );
        let r_enc = parse_responses(sse_enc.as_bytes(), &c, &mut |_| {}).unwrap();
        assert_eq!(r_enc.content.len(), 1);
        assert_eq!(r_enc.content[0]["thinking"], "Thinking...");
        assert_eq!(r_enc.content[0]["openai_item"]["encrypted_content"], "enc_from_completed");

        // 2. response.incomplete with truncated function_call must NOT emit Delta::ToolReady and must skip executing it.
        let sse_inc_tool = concat!(
            "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_it\",\"model\":\"gpt-5\"}}\n\n",
            "data: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"id\":\"fc_1\",\"type\":\"function_call\",\"call_id\":\"c_trunc\",\"name\":\"bash\",\"arguments\":\"\"}}\n\n",
            "data: {\"type\":\"response.function_call_arguments.delta\",\"output_index\":0,\"delta\":\"{\\\"command\\\":\\\"echo\"}\n\n",
            "data: {\"type\":\"response.incomplete\",\"response\":{\"id\":\"resp_it\",\"status\":\"incomplete\",\"incomplete_details\":{\"reason\":\"max_output_tokens\"},\"output\":[{\"id\":\"fc_1\",\"type\":\"function_call\",\"status\":\"incomplete\",\"call_id\":\"c_trunc\",\"name\":\"bash\",\"arguments\":\"{\\\"command\\\":\\\"echo\"}]}}\n\n"
        );
        let mut ready = 0usize;
        let r_inc = parse_responses(sse_inc_tool.as_bytes(), &c, &mut |d| {
            if matches!(d, Delta::ToolReady(_)) {
                ready += 1;
            }
        })
        .unwrap();
        assert_eq!(ready, 0, "truncated function_call must not fire Delta::ToolReady");
        assert!(r_inc.content.iter().all(|b| b["type"] != "tool_use"), "truncated tool_use must be skipped: {:?}", r_inc.content);
        assert_eq!(r_inc.stop, "max_tokens");

        // 3. output_item.done with status == "incomplete" on function_call also suppresses ToolReady & execution.
        let sse_item_inc = concat!(
            "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_ii\",\"model\":\"gpt-5\"}}\n\n",
            "data: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"id\":\"fc_2\",\"type\":\"function_call\",\"call_id\":\"c_inc2\",\"name\":\"edit\",\"arguments\":\"\"}}\n\n",
            "data: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"id\":\"fc_2\",\"type\":\"function_call\",\"status\":\"incomplete\",\"call_id\":\"c_inc2\",\"name\":\"edit\",\"arguments\":\"{\\\"path\\\":\" }}\n\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_ii\",\"status\":\"completed\",\"output\":[{\"id\":\"fc_2\",\"type\":\"function_call\",\"status\":\"incomplete\",\"call_id\":\"c_inc2\",\"name\":\"edit\",\"arguments\":\"{\\\"path\\\":\"}]}}\n\n"
        );
        let mut ready2 = 0usize;
        let r_item_inc = parse_responses(sse_item_inc.as_bytes(), &c, &mut |d| {
            if matches!(d, Delta::ToolReady(_)) {
                ready2 += 1;
            }
        })
        .unwrap();
        assert_eq!(ready2, 0);
        assert!(r_item_inc.content.is_empty(), "incomplete function_call must be skipped: {:?}", r_item_inc.content);

        // 4. Premature Delta::TextStart is NOT emitted on output_item.added (e.g. refusal-only message gets 0 TextStart).
        let sse_refusal = concat!(
            "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_ref\",\"model\":\"gpt-5\"}}\n\n",
            "data: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"id\":\"m_1\",\"type\":\"message\",\"role\":\"assistant\",\"content\":[]}}\n\n",
            "data: {\"type\":\"response.refusal.delta\",\"output_index\":0,\"delta\":\"I cannot help with that.\"}\n\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_ref\",\"status\":\"completed\"}}\n\n"
        );
        let mut text_starts = 0usize;
        let r_ref = parse_responses(sse_refusal.as_bytes(), &c, &mut |d| {
            if matches!(d, Delta::TextStart) {
                text_starts += 1;
            }
        })
        .unwrap();
        assert_eq!(text_starts, 0, "refusal-only message must not emit Delta::TextStart");
        assert_eq!(r_ref.stop, "refusal");

        // 5. prompt_cache_key & prompt_cache_retention are gated to api.openai.com, and no_resp_include_model is per-model.
        let mut proxy_cfg = test_cfg(Auth::OpenAI, "https://proxy.example.com/v1", "gpt-5");
        proxy_cfg.raw = json!({"wire": "responses", "cache_retention": "24h"});
        let mut proxy_api = Api::new(proxy_cfg);
        proxy_api.cache_key = "sess-proxy".into();
        let msgs = vec![json!({"role": "user", "content": [{"type": "text", "text": "hi"}]})];
        let proxy_body: Value = serde_json::from_str(&proxy_api.responses_body("sys", &json!([]), &msgs)).unwrap();
        assert!(proxy_body.get("prompt_cache_key").is_none());
        assert!(proxy_body.get("prompt_cache_retention").is_none());
        assert_eq!(proxy_body["include"], json!(["reasoning.encrypted_content"]));

        proxy_api.no_resp_include_model = Some("gpt-5".into());
        let no_inc_body: Value = serde_json::from_str(&proxy_api.responses_body("sys", &json!([]), &msgs)).unwrap();
        assert!(no_inc_body.get("include").is_none());

        // Switching model re-enables `include`.
        proxy_api.cfg.model = "o3".into();
        let switched_body: Value = serde_json::from_str(&proxy_api.responses_body("sys", &json!([]), &msgs)).unwrap();
        assert_eq!(switched_body["include"], json!(["reasoning.encrypted_content"]));
    }

    // ---- Google Antigravity ----

    #[test]
    fn google_stream() {
        let sse = r#"data: {"response":{"responseId":"r1","modelVersion":"gemini-3-pro-high","candidates":[{"content":{"role":"model","parts":[{"text":"think","thought":true}]}}]}}

data: {"response":{"candidates":[{"content":{"role":"model","parts":[{"text":"Hel"}]}}],"usageMetadata":{"promptTokenCount":12,"cachedContentTokenCount":5}}}

data: {"response":{"candidates":[{"content":{"role":"model","parts":[{"text":"lo"},{"functionCall":{"name":"read","args":{"path":"a"},"id":"c1"}}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":12,"cachedContentTokenCount":5,"candidatesTokenCount":7,"thoughtsTokenCount":3}}}
"#;
        let c = AtomicBool::new(false);
        let (r, text, ready) = collect(|on| parse_google(sse.as_bytes(), &c, on));
        assert_eq!((text.as_str(), ready), ("Hello", 1));
        assert_eq!((r.id.as_str(), r.model.as_str()), ("r1", "gemini-3-pro-high"));
        assert_eq!(r.stop, "tool_use");
        assert_eq!(r.content[0]["thinking"], "think");
        assert_eq!(r.content[1]["text"], "Hello");
        assert_eq!((r.content[2]["name"].as_str(), r.content[2]["input"]["path"].as_str()), (Some("read"), Some("a")));
        assert_eq!((r.usage.input, r.usage.cache_read, r.usage.output, r.usage.reasoning), (7, 5, 7, 3));
    }

    #[test]
    fn google_stream_errors_and_truncation() {
        let c = AtomicBool::new(false);
        let e = match parse_google(r#"data: {"response":{"error":{"message":"bad token"}}}"#.as_bytes(), &c, &mut |_| {}) {
            Err(e) => e,
            Ok(_) => panic!("expected an error"),
        };
        assert!(e.contains("bad token"), "{e}");
        let e = match parse_google("".as_bytes(), &c, &mut |_| {}) {
            Err(e) => e,
            Ok(_) => panic!("expected an error"),
        };
        assert!(e.contains("truncated"), "{e}");
        // A plain-text answer without a finishReason still counts as complete.
        let r = parse_google(r#"data: {"candidates":[{"content":{"parts":[{"text":"ok"}]}}]}"#.as_bytes(), &c, &mut |_| {}).unwrap();
        assert_eq!((r.content[0]["text"].as_str(), r.stop.as_str()), (Some("ok"), ""));
    }

    #[test]
    fn google_history_roles_tools_and_images() {
        let msgs = vec![
            json!({"role": "user", "content": [{"type": "text", "text": "q"}, {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "QUJD"}}]}),
            json!({"role": "assistant", "content": [{"type": "thinking", "thinking": "hmm"}, {"type": "tool_use", "id": "t1", "name": "read", "input": {"path": "a"}}]}),
            json!({"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t1", "content": [{"type": "text", "text": "body"}]}]}),
            json!({"role": "user", "content": [{"type": "text", "text": "more"}]}),
        ];
        let c = to_google_contents(&msgs);
        assert_eq!(c.len(), 3);
        assert_eq!((c[0]["role"].as_str(), c[0]["parts"].as_array().unwrap().len()), (Some("user"), 2));
        assert_eq!(c[0]["parts"][1]["inlineData"]["mimeType"], "image/png");
        assert_eq!(c[1]["role"], "model");
        let call = &c[1]["parts"][0];
        assert_eq!((call["functionCall"]["name"].as_str(), call["functionCall"]["id"].as_str()), (Some("read"), Some("t1")));
        // The signature belongs to the part, not to the functionCall object.
        assert!(call["thoughtSignature"].is_string());
        assert!(call["functionCall"]["thoughtSignature"].is_null());
        // The tool result names the function it answers, and the next user turn merges in.
        assert_eq!(c[2]["parts"].as_array().unwrap().len(), 2);
        let resp = &c[2]["parts"][0]["functionResponse"];
        assert_eq!((resp["name"].as_str(), resp["response"]["result"].as_str()), (Some("read"), Some("body")));
        assert_eq!(c[2]["parts"][1]["text"], "more");
    }

    #[test]
    fn google_tools_drop_rejected_schema_keys() {
        let tools = json!({"tools": [{"name": "read", "description": "r", "input_schema": {
            "$schema": "http://json-schema.org/draft-07/schema#",
            "type": "object",
            "title": "Read",
            "properties": {
                "path": {"type": "string", "default": "x", "examples": ["a"]},
                "mode": {"type": ["string", "null"], "const": "fast"},
                "n": {"type": "integer"}
            },
            "required": ["path"],
            "additionalProperties": false
        }}]});
        let d = google_tools(&tools);
        assert_eq!(d.len(), 1);
        let p = &d[0]["parameters"];
        assert_eq!(p["type"], "object");
        assert!(p.get("$schema").is_none() && p.get("title").is_none());
        assert!(p["properties"]["path"].get("default").is_none() && p["properties"]["path"].get("examples").is_none());
        assert_eq!((p["properties"]["mode"]["type"].as_str(), p["properties"]["mode"]["enum"].clone()), (Some("string"), json!(["fast"])));
        assert_eq!(p["required"], json!(["path"]));
        assert_eq!(p["additionalProperties"], json!(false));
    }

    #[test]
    fn google_urls_fall_back_only_between_antigravity_roots() {
        let urls = google_urls("https://daily-cloudcode-pa.googleapis.com/");
        assert_eq!(urls, vec!["https://daily-cloudcode-pa.googleapis.com".to_string(), "https://cloudcode-pa.googleapis.com".to_string()]);
        // Old sandbox root: known as an Antigravity root, so it also falls forward.
        assert_eq!(
            google_urls("https://daily-cloudcode-pa.sandbox.googleapis.com/"),
            vec!["https://daily-cloudcode-pa.sandbox.googleapis.com".to_string(), "https://cloudcode-pa.googleapis.com".to_string()]
        );
        assert_eq!(google_urls("https://cloudcode-pa.googleapis.com"), vec!["https://cloudcode-pa.googleapis.com".to_string()]);
        let proxy = google_urls("https://proxy.test");
        assert_eq!(proxy, vec!["https://proxy.test".to_string()]);
    }

    #[test]
    fn google_tools_accepts_atom_tool_defs() {
        let d = google_tools(&crate::tools::defs(true, true));
        // Every schema must survive the Google schema rules, in either mode.
        let all = google_tools(&crate::tools::all_defs(true, true));
        assert!(!d.is_empty() && d.len() <= all.len(), "{} vs {}", d.len(), all.len());
        fn check(v: &Value, depth: usize) {
            if depth > 8 {
                return;
            }
            if let Some(o) = v.as_object() {
                for k in ["$schema", "$ref", "$defs", "definitions", "default", "examples", "title", "const"] {
                    assert!(o.get(k).is_none(), "forbidden key {k} in {v}");
                }
                for (_, sub) in o {
                    check(sub, depth + 1);
                }
            }
            if let Some(a) = v.as_array() {
                for s in a {
                    check(s, depth + 1);
                }
            }
        }
        check(&Value::Array(d.clone()), 0);
        check(&Value::Array(all.clone()), 0);
        for t in d.iter().chain(all.iter()) {
            let n = t["name"].as_str().unwrap();
            assert!(n.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_'), "{n}");
            assert!(!n.contains('/') && n.len() <= 64, "{n}");
            assert_eq!(t["parameters"]["type"], "object", "{n}");
        }
    }

    #[test]
    fn google_models_and_generation_config() {
        let api = Api::new(test_cfg(Auth::Google, crate::config::ANTIGRAVITY_ENDPOINTS[0], "gemini-3-pro-high"));
        let gc = api.google_config();
        assert_eq!(gc["maxOutputTokens"], 100);
        assert!(gc.get("thinkingConfig").is_none());
        let mut cfg = test_cfg(Auth::Google, crate::config::ANTIGRAVITY_ENDPOINTS[0], "claude-opus-4-6-thinking");
        cfg.max_tokens = 32_000;
        let gc = Api::new(cfg).google_config();
        assert_eq!(gc["thinkingConfig"], json!({"includeThoughts": true, "thinkingBudget": 16_000}));
        let ids: Vec<String> = google_models().into_iter().map(|m| m.id).collect();
        assert!(!ids.is_empty(), "no models at all");
        let live = crate::config::agy_models();
        if live.is_empty() {
            // No `agy` here: the fallback list is used verbatim.
            assert_eq!(ids, GOOGLE_MODEL_IDS.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        } else {
            // The installed CLI's list is authoritative and changes as Google
            // rotates models, so compare rather than pinning ids here.
            assert_eq!(ids, live.to_vec());
        }
    }

    #[test]
    fn openai_reasoning_mid_loop_kimi_and_anthropic_fallback() {
        // 1. Mid-tool-loop user message containing tool_result + [atom: reminder] text (or malformed image)
        //    must NOT advance last_real_user_idx and strip active turn's reasoning_content!
        let mid_loop = vec![
            json!({"role": "user", "content": [{"type": "text", "text": "fix the bug"}]}),
            json!({"role": "assistant", "content": [
                {"type": "thinking", "thinking": "round 1 reasoning", "openai_reasoning": true},
                {"type": "tool_use", "id": "c1", "name": "read", "input": {"path": "a.rs"}}
            ]}),
            json!({"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "c1", "content": "fn main() {}"},
                {"type": "text", "text": "[atom: 20 tool rounds into this turn. Stay on it.]"}
            ]}),
            json!({"role": "assistant", "content": [
                {"type": "thinking", "thinking": "round 2 reasoning", "openai_reasoning": true},
                {"type": "tool_use", "id": "c2", "name": "read", "input": {"path": "b.rs"}}
            ]}),
            json!({"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "c2", "content": "ok"},
                {"type": "image", "source": {"media_type": "image/png"}}
            ]}),
        ];
        let oa_loop = to_openai("sys", &mid_loop);
        assert_eq!(oa_loop[2]["reasoning_content"], "round 1 reasoning");
        assert_eq!(oa_loop[5]["reasoning_content"], "round 2 reasoning");

        // 2. Kimi / Moonshot retains prior-turn tool_calls reasoning_content (and emits " " fallback if missing),
        //    while non-Kimi OpenAI strips prior-turn reasoning_content!
        let prior_turns = vec![
            json!({"role": "user", "content": [{"type": "text", "text": "turn 1"}]}),
            json!({"role": "assistant", "content": [
                {"type": "thinking", "thinking": "prior tool thought", "openai_reasoning": true},
                {"type": "tool_use", "id": "p1", "name": "read", "input": {"path": "x.rs"}}
            ]}),
            json!({"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "p1", "content": "x"}
            ]}),
            json!({"role": "assistant", "content": [
                {"type": "tool_use", "id": "p2", "name": "read", "input": {"path": "y.rs"}}
            ]}),
            json!({"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "p2", "content": "y"}
            ]}),
            json!({"role": "assistant", "content": [
                {"type": "thinking", "thinking": "final answer thought", "openai_reasoning": true},
                {"type": "text", "text": "done turn 1"}
            ]}),
            json!({"role": "user", "content": [{"type": "text", "text": "turn 2"}]}),
        ];
        // DeepSeek (non-Kimi) strips all prior-turn reasoning.
        let ds_api = Api::new(test_cfg(Auth::OpenAI, "https://api.deepseek.com/v1", "deepseek-reasoner"));
        let ds_body: Value = serde_json::from_str(&ds_api.openai_body("sys", &json!([]), &prior_turns)).unwrap();
        let ds_msgs = ds_body["messages"].as_array().unwrap();
        assert!(ds_msgs[2].get("reasoning_content").is_none());
        assert!(ds_msgs[4].get("reasoning_content").is_none());
        assert!(ds_msgs[6].get("reasoning_content").is_none());

        // Kimi model (even via OpenRouter) & Moonshot host keep reasoning_content on prior tool_calls + " " fallback!
        for (url, model) in [
            ("https://openrouter.ai/api/v1", "moonshotai/kimi-k2.5"),
            ("https://api.moonshot.ai/v1", "moonshot-v1-auto"),
        ] {
            let api = Api::new(test_cfg(Auth::OpenAI, url, model));
            let body: Value = serde_json::from_str(&api.openai_body("sys", &json!([]), &prior_turns)).unwrap();
            let ms = body["messages"].as_array().unwrap();
            assert_eq!(ms[2]["reasoning_content"], "prior tool thought", "{url} {model}");
            assert_eq!(ms[4]["reasoning_content"], " ", "missing reasoning on tool_calls needs space fallback for {url} {model}");
            assert!(ms[6].get("reasoning_content").is_none(), "final text-only prior turn needs no reasoning_content");
        }

        // 3. Anthropic strip_openai_reasoning never leaves an empty "content": [] array!
        let mut reasoning_only = vec![
            json!({"role": "user", "content": [{"type": "text", "text": "hi"}]}),
            json!({"role": "assistant", "content": [
                {"type": "thinking", "thinking": "only openai reasoning", "openai_reasoning": true}
            ]}),
            json!({"role": "user", "content": [{"type": "text", "text": "continue"}]}),
        ];
        let ant_api = Api::new(test_cfg(Auth::Anthropic, "https://api.anthropic.com", "claude-sonnet-4"));
        let body: Value = serde_json::from_str(&ant_api.anthropic_body("sys", &json!([]), &mut reasoning_only, &Mode::Plain, Some(2), false)).unwrap();
        let asst_content = body["messages"][1]["content"].as_array().unwrap();
        assert_eq!(asst_content.len(), 1);
        assert_eq!(asst_content[0]["type"], "text");
        assert_eq!(asst_content[0]["text"], "(reasoning omitted)");
    }
}
