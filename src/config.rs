use crate::Res;
use crate::api::ModelInfo;
use crate::providers::Provider;
use serde_json::{Value, json};
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// Public OAuth client id of Claude Code, used to refresh its tokens.
const CLAUDE_CLIENT_ID: &str = "9d1c250a-e61b-44d9-88ed-5944d1962f5e";
const CLAUDE_REFRESH_URLS: [&str; 2] = [
    "https://console.anthropic.com/v1/oauth/token",
    "https://platform.claude.com/v1/oauth/token",
];
const DEFAULT_MODEL: &str = "claude-opus-5-5";

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Auth {
    Claude,
    Anthropic,
    OpenAI,
}

impl Auth {
    /// The `auth` value in config.json.
    pub fn name(self) -> &'static str {
        match self {
            Auth::Claude => "claude",
            Auth::Anthropic => "anthropic",
            Auth::OpenAI => "openai",
        }
    }
}

#[derive(Clone)]
pub struct Config {
    /// The config.json this was parsed from (for switching providers).
    pub raw: Value,
    pub auth: Auth,
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    /// 0 = don't send (OpenAI-compatible default).
    pub max_tokens: u64,
    pub effort: Option<String>,
    /// Compact once the context reaches this many tokens.
    pub compact_at: u64,
    pub fallbacks: bool,
    /// Anthropic message threads: send only new turns each request.
    pub threads: bool,
    /// Stream tool inputs as they're generated.
    pub eager: bool,
    /// Fast output mode (supported Anthropic models, premium price).
    pub fast: bool,
    /// Keep the prompt cache warm this many minutes while idle (0 = off).
    pub keepalive_min: u64,
    /// Ask Anthropic models that think by default for readable thinking summaries.
    pub show_thinking: bool,
    /// No explicit context size: derive `compact_at` from model discovery.
    pub compact_auto: bool,
    pub compact_cap: u64,
    /// Brave Search API key for the search tool (DuckDuckGo otherwise).
    pub search_key: Option<String>,
    /// Model for `task` subagents (default: the main model).
    pub subagent_model: Option<String>,
}

/// Write through a synced temp file and rename, so a crash or power loss
/// leaves either the old file or the new one, never a torn one.
pub fn write_atomic(path: &Path, data: &[u8]) -> std::io::Result<()> {
    use std::io::Write as _;
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let mut f = fs::File::create(&tmp)?;
    f.write_all(data)?;
    f.sync_data()?;
    fs::rename(&tmp, path)
}

pub fn home() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."))
}

fn xdg(var: &str, fallback: &str) -> PathBuf {
    std::env::var_os(var)
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| home().join(fallback))
        .join("atom")
}

pub fn config_dir() -> PathBuf {
    xdg("XDG_CONFIG_HOME", ".config")
}

pub fn data_dir() -> PathBuf {
    xdg("XDG_DATA_HOME", ".local/share")
}

pub fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

/// Config file, or `ANTHROPIC_API_KEY` from the environment when there is none.
pub fn load() -> Option<Config> {
    let v: Value = match fs::read_to_string(config_dir().join("config.json")) {
        Ok(s) => serde_json::from_str(&s).ok()?,
        Err(_) => json!({"auth": "anthropic", "api_key": std::env::var("ANTHROPIC_API_KEY").ok()?}),
    };
    parse(&v)
}

/// The config for another provider: the same settings with its endpoint and key.
/// Explicit context sizes belong to the default model, so they are dropped.
pub fn for_provider(raw: &Value, p: &Provider) -> Option<Config> {
    let mut v = raw.clone();
    let o = v.as_object_mut()?;
    o.remove("context_window");
    o.remove("compact_at");
    o.insert("auth".into(), p.auth.name().into());
    o.insert("base_url".into(), p.base_url.clone().into());
    o.insert("api_key".into(), p.api_key.clone().into());
    parse(&v)
}

fn parse(v: &Value) -> Option<Config> {
    let s = |k: &str| v[k].as_str().map(String::from);
    let auth = match s("auth")?.as_str() {
        "claude" => Auth::Claude,
        "anthropic" => Auth::Anthropic,
        "openai" => Auth::OpenAI,
        _ => return None,
    };
    let base_url = match auth {
        Auth::Claude => "https://api.anthropic.com".into(),
        Auth::Anthropic => s("base_url").unwrap_or_else(|| "https://api.anthropic.com".into()),
        Auth::OpenAI => s("base_url").unwrap_or_else(|| "https://api.openai.com/v1".into()),
    }
    .trim_end_matches('/')
    .to_string();
    let mut api_key = s("api_key").unwrap_or_default();
    if let Some(var) = api_key.strip_prefix('$') {
        api_key = std::env::var(var).unwrap_or_default();
    }
    let oa = auth == Auth::OpenAI;
    // Anthropic-only extras stay off for other providers and proxies.
    let official = auth != Auth::OpenAI && base_url.contains("api.anthropic.com");
    let flag = |k: &str, d: bool| v[k].as_bool().unwrap_or(d);
    let explicit = v["compact_at"].as_u64().or(v["context_window"].as_u64().map(|w| w * 4 / 5));
    // The default compaction point: requests carry the whole context, so
    // their cost grows with it, and models work less reliably deep into huge
    // windows. With no explicit size, discovery lowers it to 80% of a smaller
    // window (an overflow error teaches it too).
    let compact_cap = 256_000;
    let mut search_key = s("brave_api_key").or_else(|| std::env::var("BRAVE_API_KEY").ok());
    if let Some(var) = search_key.clone().and_then(|k| k.strip_prefix('$').map(String::from)) {
        search_key = std::env::var(var).ok();
    }
    Some(Config {
        raw: v.clone(),
        fallbacks: flag("fallbacks", auth == Auth::Anthropic && official),
        threads: flag("threads", official),
        eager: flag("eager_tools", official),
        fast: flag("fast", false),
        show_thinking: flag("show_thinking", true),
        // Off by default: each ping resends the whole context, which counts
        // against usage limits even when it is a cache hit.
        keepalive_min: v["keepalive_min"].as_u64().unwrap_or(0),
        max_tokens: v["max_tokens"].as_u64().unwrap_or(if oa { 0 } else { 32_000 }),
        effort: s("effort"),
        compact_at: explicit.unwrap_or(compact_cap),
        compact_auto: explicit.is_none(),
        compact_cap,
        search_key: search_key.filter(|k| !k.is_empty()),
        subagent_model: s("subagent_model"),
        model: s("model").unwrap_or_else(|| DEFAULT_MODEL.into()),
        auth,
        base_url,
        api_key,
    })
}

fn ask(q: &str) -> Res<String> {
    print!("{q}");
    io::stdout().flush().ok();
    let mut s = String::new();
    io::stdin().read_line(&mut s).map_err(|e| e.to_string())?;
    Ok(s.trim().to_string())
}

fn or(s: String, d: &str) -> String {
    if s.is_empty() { d.to_string() } else { s }
}

/// (label, wire format, base url; empty = ask)
const PRESETS: [(&str, &str, &str); 4] = [
    ("Claude Code subscription (~/.claude/.credentials.json)", "claude", ""),
    ("Anthropic API key", "anthropic", "https://api.anthropic.com"),
    ("OpenAI", "openai", "https://api.openai.com/v1"),
    ("OpenRouter", "openai", "https://openrouter.ai/api/v1"),
];
/// Numbered pick from discovered models; a number, a name, or part of a name.
fn pick_model(list: &[ModelInfo], default: &str) -> Res<String> {
    if list.is_empty() {
        let m = if default.is_empty() { ask("model: ")? } else { or(ask(&format!("model [{default}]: "))?, default) };
        return if m.is_empty() { Err("model is required".into()) } else { Ok(m) };
    }
    for (i, m) in list.iter().take(40).enumerate() {
        let ctx = m.ctx.map_or(String::new(), |c| format!("  ({}k context)", c / 1000));
        println!("  {:>2}) {}{ctx}", i + 1, m.id);
    }
    if list.len() > 40 {
        println!("  … {} more; type a name", list.len() - 40);
    }
    let def = if list.iter().any(|m| m.id == default) { default } else { &list[0].id };
    let a = or(ask(&format!("model [{def}]: "))?, def);
    if let Some(m) = a.parse::<usize>().ok().and_then(|n| list.get(n.wrapping_sub(1))) {
        return Ok(m.id.clone());
    }
    Ok(list.iter().find(|m| m.id == a).or_else(|| list.iter().find(|m| m.id.contains(&a))).map_or(a, |m| m.id.clone()))
}

pub fn login() -> Res<()> {
    // (label, wire format, base url, saved key; None = ask)
    let found = crate::providers::discover(&home(), &|k| std::env::var(k).ok());
    let mut opts: Vec<(String, &str, String, Option<String>)> = found
        .into_iter()
        .map(|p| {
            let key = p.env_var.as_ref().map_or(p.api_key.clone(), |v| format!("${v}"));
            (format!("{} ({})", p.name, p.source), p.auth.name(), p.base_url, Some(key))
        })
        .collect();
    opts.extend(PRESETS.iter().map(|&(l, a, b)| (l.to_string(), a, b.to_string(), None)));
    opts.push(("other OpenAI-compatible endpoint".into(), "openai", String::new(), None));
    opts.push(("other Anthropic-compatible endpoint".into(), "anthropic", String::new(), None));
    println!("atom login");
    for (i, (label, _, _, _)) in opts.iter().enumerate() {
        println!("  {}) {label}", i + 1);
    }
    let c = or(ask("choice [1]: ")?, "1");
    let (_, auth, base, saved) = c.parse::<usize>().ok().and_then(|n| opts.get(n.wrapping_sub(1))).ok_or("invalid choice")?.clone();
    if auth == "claude" && !claude_creds().exists() {
        return Err("~/.claude/.credentials.json not found; log in with `claude` first".into());
    }
    let local = base.starts_with("http://localhost");
    let mut v = json!({"auth": auth});
    if auth != "claude" {
        let base = if base.is_empty() { ask("base url: ")? } else { base };
        if base.is_empty() {
            return Err("base url is required".into());
        }
        let key = match saved {
            Some(k) => k,
            None if local => String::new(),
            None => ask("api key (or $ENV_VAR, empty for none): ")?,
        };
        v["base_url"] = base.into();
        v["api_key"] = key.into();
    }
    // Discover models (and their context windows) with the new credentials.
    let mut api = crate::api::Api::new(parse(&v).ok_or("invalid settings")?);
    let list = api.models().unwrap_or_else(|e| {
        println!("(couldn't list models: {e})");
        vec![]
    });
    let model = pick_model(&list, if auth == "openai" { "" } else { DEFAULT_MODEL })?;
    let ctx = list.iter().find(|m| m.id == model).and_then(|m| m.ctx).or_else(|| api.local_ctx(&model));
    let official = auth == "claude" || v["base_url"].as_str().is_some_and(|b| b.contains("api.anthropic.com"));
    if ctx.is_none() && !official {
        let w = or(ask("context window in tokens [128000]: ")?, "128000");
        v["context_window"] = w.parse::<u64>().map_err(|_| "context window must be a number")?.into();
    }
    v["model"] = model.into();
    let dir = config_dir();
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let path = dir.join("config.json");
    write_private(&path, &serde_json::to_string_pretty(&v).unwrap_or_default())?;
    println!("saved {}", path.display());
    Ok(())
}

fn write_private(path: &std::path::Path, s: &str) -> Res<()> {
    use std::os::unix::fs::OpenOptionsExt;
    fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)
        .and_then(|mut f| f.write_all(s.as_bytes()))
        .map_err(|e| format!("{}: {e}", path.display()))
}

fn claude_creds() -> PathBuf {
    home().join(".claude/.credentials.json")
}

/// Current Claude Code OAuth access token; re-reads the credentials file and
/// refreshes (writing the rotated tokens back) when it is about to expire.
pub fn claude_token(cache: &mut Option<(String, u64)>) -> Res<String> {
    let now = now_ms();
    if let Some((t, exp)) = cache {
        if *exp > now + 60_000 {
            return Ok(t.clone());
        }
    }
    let path = claude_creds();
    let raw = fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut v: Value = serde_json::from_str(&raw).map_err(|e| format!("{}: {e}", path.display()))?;
    let o = &v["claudeAiOauth"];
    let tok = o["accessToken"].as_str().ok_or("no claudeAiOauth.accessToken in credentials")?.to_string();
    let exp = o["expiresAt"].as_u64().unwrap_or(0);
    if exp > now + 60_000 {
        *cache = Some((tok.clone(), exp));
        return Ok(tok);
    }
    let rt = o["refreshToken"].as_str().ok_or("Claude token expired; run `claude` to refresh it")?;
    let body = json!({"grant_type": "refresh_token", "refresh_token": rt, "client_id": CLAUDE_CLIENT_ID}).to_string();
    let mut last = String::new();
    for url in CLAUDE_REFRESH_URLS {
        let r = match ureq::post(url).set("content-type", "application/json").send_string(&body) {
            Ok(r) => r,
            Err(e) => {
                last = e.to_string();
                continue;
            }
        };
        let j: Value = serde_json::from_reader(r.into_reader()).map_err(|e| e.to_string())?;
        let at = j["access_token"].as_str().ok_or("token refresh: no access_token")?.to_string();
        let exp = now + j["expires_in"].as_u64().unwrap_or(3600) * 1000;
        let o = v["claudeAiOauth"].as_object_mut().ok_or("bad credentials file")?;
        o.insert("accessToken".into(), at.clone().into());
        o.insert("expiresAt".into(), exp.into());
        if let Some(r) = j["refresh_token"].as_str() {
            o.insert("refreshToken".into(), r.into());
        }
        write_private(&path, &v.to_string())?;
        *cache = Some((at.clone(), exp));
        return Ok(at);
    }
    Err(format!("Claude token refresh failed ({last}); run `claude` once to refresh it"))
}
