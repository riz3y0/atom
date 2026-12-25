use crate::Res;
use crate::api::ModelInfo;
use crate::providers::Provider;
use serde_json::{Value, json};
use std::ffi::OsString;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Public OAuth client id of Claude Code, used to refresh its tokens.
const CLAUDE_CLIENT_ID: &str = "9d1c250a-e61b-44d9-88ed-5944d1962f5e";
const CLAUDE_REFRESH_URLS: [&str; 2] = [
    "https://console.anthropic.com/v1/oauth/token",
    "https://platform.claude.com/v1/oauth/token",
];
const DEFAULT_MODEL: &str = "claude-opus-5-5";
/// Antigravity's default model (Google Antigravity subscription login).
pub const DEFAULT_GOOGLE_MODEL: &str = "gemini-4-neon-high";

/// Public OAuth client of the Antigravity IDE, used to sign in with a Google
/// account and spend its subscription quota.
const GOOGLE_CLIENT_ID: &str = "1071006060591-tmhssin2h21lcre235vtolojh4g403ep.apps.googleusercontent.com";
const GOOGLE_CLIENT_SECRET: &str = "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";
const GOOGLE_AUTH_URL: &str = "https://accounts.google.com/o/oauth2/v2/auth";
const GOOGLE_TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
const GOOGLE_USERINFO_URL: &str = "https://www.googleapis.com/oauth2/v1/userinfo?alt=json";
const GOOGLE_CALLBACK_PORT: u16 = 36742;
const GOOGLE_REDIRECT_URI: &str = "http://localhost:36742/oauth-callback";
/// Public OAuth client of the Codex CLI, used to sign in with a ChatGPT
/// account and spend its subscription quota.
const OPENAI_CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
const OPENAI_AUTH_URL: &str = "https://auth.openai.com/oauth/authorize";
const OPENAI_TOKEN_URL: &str = "https://auth.openai.com/oauth/token";
const OPENAI_CALLBACK_PORT: u16 = 1455;
const OPENAI_REDIRECT_URI: &str = "http://localhost:1455/auth/callback";
/// The Codex backend that serves ChatGPT-plan requests (Responses API).
pub const CHATGPT_BASE: &str = "https://chatgpt.com/backend-api/codex";
pub const DEFAULT_CHATGPT_MODEL: &str = "gpt-6.3-astra";
const GOOGLE_SCOPES: [&str; 5] = [
    "https://www.googleapis.com/auth/cloud-platform",
    "https://www.googleapis.com/auth/userinfo.email",
    "https://www.googleapis.com/auth/userinfo.profile",
    "https://www.googleapis.com/auth/cclog",
    "https://www.googleapis.com/auth/experimentsandconfigs",
];
/// Antigravity API roots, in fallback order. The `daily` root is the one the
/// Antigravity CLI itself talks to: the production root answers consumer
/// requests with `429 RESOURCE_EXHAUSTED` even when quota is free.
pub const ANTIGRAVITY_ENDPOINTS: [&str; 2] =
    ["https://daily-cloudcode-pa.googleapis.com", "https://cloudcode-pa.googleapis.com"];
/// Version sent when the `agy` CLI isn't installed; the API rejects old ones.
const ANTIGRAVITY_VERSION: &str = "1.5.28";
/// Client number the Antigravity CLI reports in its user-agent.
const ANTIGRAVITY_CLIENT: &str = "1040625269";
static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
static CLAUDE_TOKEN: OnceLock<Mutex<Option<(String, u64)>>> = OnceLock::new();
static CLAUDE_REFRESH_LOCK: OnceLock<Mutex<()>> = OnceLock::new();
static CLAUDE_REJECTED_TOKEN: OnceLock<Mutex<Option<String>>> = OnceLock::new();
static GOOGLE_TOKEN: OnceLock<Mutex<Option<(String, u64)>>> = OnceLock::new();
static GOOGLE_REFRESH_LOCK: OnceLock<Mutex<()>> = OnceLock::new();
static GOOGLE_REJECTED_TOKEN: OnceLock<Mutex<Option<String>>> = OnceLock::new();
static CHATGPT_TOKEN: OnceLock<Mutex<Option<(String, String, u64)>>> = OnceLock::new();
static CHATGPT_REFRESH_LOCK: OnceLock<Mutex<()>> = OnceLock::new();
static CHATGPT_REJECTED_TOKEN: OnceLock<Mutex<Option<String>>> = OnceLock::new();
static GOOGLE_PROJECT_CACHE: OnceLock<Mutex<String>> = OnceLock::new();

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Auth {
    Claude,
    Anthropic,
    OpenAI,
    /// Google Antigravity subscription, via Google OAuth.
    Google,
    /// ChatGPT subscription (Plus/Pro/...), via OpenAI OAuth like the Codex CLI.
    ChatGpt,
}

impl Auth {
    /// Speaks the OpenAI wire formats (chat completions or Responses).
    pub fn openai_wire(self) -> bool {
        matches!(self, Auth::OpenAI | Auth::ChatGpt)
    }

    /// The `auth` value in config.json.
    pub fn name(self) -> &'static str {
        match self {
            Auth::Claude => "claude",
            Auth::Anthropic => "anthropic",
            Auth::OpenAI => "openai",
            Auth::Google => "google",
            Auth::ChatGpt => "chatgpt",
        }
    }
}

/// Where the `search` tool looks for results: keyed web APIs first, then a
/// SearXNG instance if configured, then DuckDuckGo, and finally the keyless
/// Stack Exchange, Hacker News and Wikipedia APIs.
#[derive(Clone, Default, Debug)]
pub struct Search {
    /// Brave Search API key.
    pub brave: Option<String>,
    /// Google Programmable Search (Custom Search JSON API): key and engine id.
    pub google_cse: Option<(String, String)>,
    /// Tavily API key.
    pub tavily: Option<String>,
    /// SearXNG roots, tried in order (self-hosted or any instance with JSON on).
    pub searx: Vec<String>,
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
    /// No explicit budget: derive the compaction point from the model's real
    /// window, its price, and the 64-80k band.
    pub compact_auto: bool,
    /// Optional ceiling on the derived budget (`0` = the 64-80k band).
    pub compact_cap: u64,
    /// Web search engines for the search tool (keys and instance URLs).
    pub search: Search,
    /// Model for `task` subagents (default: the main model).
    pub subagent_model: Option<String>,
}

impl Config {
    /// Prompt cache TTL override from `config.json` (e.g. `"1h"`).
    pub fn cache_ttl(&self) -> Option<&str> {
        self.raw["cache_ttl"].as_str().filter(|s| !s.is_empty())
    }

    /// OpenAI `prompt_cache_retention` override from `config.json` (e.g. `"24h"`).
    pub fn cache_retention(&self) -> Option<&str> {
        self.raw["cache_retention"].as_str().filter(|s| !s.is_empty())
    }

    /// OpenAI wire protocol preference from `config.json` (`"auto"`, `"responses"`, `"completions"`).
    pub fn wire(&self) -> &str {
        let wire = self.raw["wire"].as_str().filter(|s| !s.is_empty()).unwrap_or("auto");
        if self.auth == Auth::OpenAI && wire.eq_ignore_ascii_case("auto") && self.raw["base_url"].as_str().is_some_and(|url| url.trim_end_matches('/').ends_with("/responses")) {
            return "responses";
        }
        wire
    }

    /// An explicit ceiling on the context sent per request (`"working_set": N`,
    /// 0 = off). Off by default: the compaction point is now derived from the
    /// model's real window and from what the provider actually charges for a
    /// re-sent token (see `Agent::context_plan`), which needs no guess about
    /// the endpoint. Set it only to force a hard budget.
    pub fn working_set(&self) -> Option<u64> {
        self.raw["working_set"].as_u64().filter(|n| *n > 0).map(|n| n.max(16_000))
    }

    /// The model's real context window, as stated by `"context_window"` in
    /// `config.json` (a fact about the model, not a budget: a window the
    /// provider reports bigger than this wins).
    pub fn context_window(&self) -> Option<u64> {
        self.raw["context_window"].as_u64().filter(|w| *w > 0)
    }

    /// Context pruning strategy from `config.json` (`"auto"` default, `"slim"`, `"cache"`).
    #[allow(dead_code)]
    pub fn context_mode(&self) -> &str {
        match self.raw["context_mode"].as_str() {
            Some("cache") => "cache",
            Some("slim") => "slim",
            _ => "auto",
        }
    }

    /// Whether LSP integration is enabled (default `true`).
    #[allow(dead_code)]
    pub fn lsp_enabled(&self) -> bool {
        self.raw["lsp"].as_bool().unwrap_or(true)
    }

    /// Whether OS command sandboxing is enabled (default `false`).
    #[allow(dead_code)]
    pub fn sandbox(&self) -> bool {
        self.raw["sandbox"].as_bool().unwrap_or(false)
    }

    /// Whether adaptive reasoning effort is enabled (default `true`).
    #[allow(dead_code)]
    pub fn adaptive_effort(&self) -> bool {
        self.raw["adaptive_effort"].as_bool().unwrap_or(true)
    }

    /// Changes one setting in place (null = its default); the rest keeps its session value.
    pub fn set(&mut self, key: &str, val: &Value) {
        if !self.raw.is_object() {
            self.raw = json!({});
        }
        if let Some(o) = self.raw.as_object_mut() {
            if val.is_null() {
                o.remove(key);
            } else {
                o.insert(key.into(), val.clone());
            }
        }
        let Some(new) = parse(&self.raw) else { return };
        match key {
            "model" => self.model = new.model,
            "threads" => self.threads = new.threads,
            "eager_tools" => self.eager = new.eager,
            "fallbacks" => self.fallbacks = new.fallbacks,
            "effort" => self.effort = new.effort,
            "fast" => self.fast = new.fast,
            "max_tokens" => self.max_tokens = new.max_tokens,
            "show_thinking" => self.show_thinking = new.show_thinking,
            "keepalive_min" => self.keepalive_min = new.keepalive_min,
            "compact_at" => (self.compact_at, self.compact_auto) = (new.compact_at, new.compact_auto),
            "compact_cap" => self.compact_cap = new.compact_cap,
            "subagent_model" => self.subagent_model = new.subagent_model,
            "brave_api_key" | "google_cse_key" | "google_cse_cx" | "tavily_api_key" | "searx_url" => self.search = new.search,
            _ => {}
        }
    }
}

/// Extract the host (without scheme, userinfo, port, or path) from a URL.
/// Keeps IPv6 brackets (e.g. `"[::1]"`).
pub(crate) fn url_host(url: &str) -> &str {
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    let auth = rest.split(['/', '?', '#']).next().unwrap_or(rest);
    let hp = auth.rsplit_once('@').map_or(auth, |(_, h)| h);
    if hp.starts_with('[') {
        hp.find(']').map_or(hp, |i| &hp[..=i])
    } else {
        hp.split(':').next().unwrap_or(hp)
    }
}

/// Whether `s` is a valid `$ENV_VAR` identifier (non-empty ASCII alphanumeric or `_`).
pub(crate) fn is_env_var(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

fn resolve_key(raw: &str) -> String {
    if let Some(var) = raw.strip_prefix('$').filter(|v| is_env_var(v)) {
        std::env::var(var).unwrap_or_default()
    } else {
        raw.to_string()
    }
}

fn write_atomic_inner(path: &Path, data: &[u8], private: bool) -> io::Result<()> {
    #[cfg(not(unix))]
    let _ = private;
    let target = match fs::symlink_metadata(path) {
        Ok(m) if m.file_type().is_symlink() => match fs::canonicalize(path) {
            Ok(real) => real,
            Err(_) => match fs::read_link(path) {
                Ok(link) if link.is_absolute() => link,
                Ok(link) => path.parent().map_or(link.clone(), |p| p.join(link)),
                Err(_) => path.to_path_buf(),
            },
        },
        _ => path.to_path_buf(),
    };
    #[cfg(unix)]
    let existing_perms = if private { None } else { fs::metadata(&target).ok().map(|m| m.permissions()) };

    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let mut tmp_name = OsString::from(target.file_name().unwrap_or_else(|| std::ffi::OsStr::new("file")));
    tmp_name.push(format!(".atom.{}.{seq}.tmp", std::process::id()));
    let tmp = match target.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.join(tmp_name),
        _ => PathBuf::from(tmp_name),
    };

    let mut opts = fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    if private {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }

    let mut f = opts.open(&tmp)?;
    let write_res = (|| -> io::Result<()> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if private {
                f.set_permissions(fs::Permissions::from_mode(0o600))?;
            } else if let Some(perms) = existing_perms {
                if f.set_permissions(perms.clone()).is_err() {
                    let _ = f.set_permissions(fs::Permissions::from_mode(perms.mode() & 0o777));
                }
            }
        }
        f.write_all(data)?;
        f.sync_data()?;
        Ok(())
    })();
    drop(f);
    if let Err(e) = write_res {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    if let Err(e) = rename_replace(&tmp, &target) {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    #[cfg(unix)]
    if let Some(dir) = target.parent() {
        let dir = if dir.as_os_str().is_empty() { Path::new(".") } else { dir };
        if let Ok(d) = fs::File::open(dir) {
            let _ = d.sync_all();
        }
    }
    Ok(())
}

/// Replace `to` with `from`. On Windows a rename over a file fails while an
/// antivirus scanner, indexer or editor briefly holds it open, or when it is
/// read-only, so clear that flag and retry for a moment before giving up.
fn rename_replace(from: &Path, to: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        if let Ok(m) = fs::metadata(to) {
            let mut p = m.permissions();
            if p.readonly() {
                #[allow(clippy::permissions_set_readonly_false)]
                p.set_readonly(false);
                let _ = fs::set_permissions(to, p);
            }
        }
        let mut wait = 10;
        loop {
            match fs::rename(from, to) {
                Err(e) if wait <= 640 && (e.kind() == io::ErrorKind::PermissionDenied || e.raw_os_error() == Some(32)) => {
                    std::thread::sleep(std::time::Duration::from_millis(wait));
                    wait *= 2;
                }
                r => return r,
            }
        }
    }
    #[cfg(not(windows))]
    fs::rename(from, to)
}

/// Write through a synced unique sibling temp file and rename, preserving
/// symlinks and existing Unix permissions, so a crash or power loss leaves
/// either the old file or the new one, never a torn one.
pub fn write_atomic(path: &Path, data: &[u8]) -> io::Result<()> {
    write_atomic_inner(path, data, false)
}

/// Atomically write sensitive data (such as credentials or config.json) with
/// mode `0o600` on Unix, never truncating the live file in place.
pub fn write_private(path: &Path, data: &[u8]) -> io::Result<()> {
    write_atomic_inner(path, data, true)
}

pub fn home() -> PathBuf {
    // On Windows HOME is often set by Git Bash/MSYS or a domain policy (a network
    // share), while every other tool (Claude Code, Codex, Node) uses USERPROFILE.
    let (first, second) = if cfg!(windows) { ("USERPROFILE", "HOME") } else { ("HOME", "USERPROFILE") };
    std::env::var_os(first)
        .filter(|v| !v.is_empty())
        .or_else(|| std::env::var_os(second).filter(|v| !v.is_empty()))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

/// $XDG_* when set; else Windows' %APPDATA% / %LOCALAPPDATA%, or ~/.config
/// and ~/.local/share elsewhere (macOS included, like most CLI tools).
fn xdg_in(home: &Path, var: &str, windows: &str, fallback: &str) -> PathBuf {
    // Process-wide config overrides belong to the current user only.
    if home != crate::config::home() {
        return home.join(fallback).join("atom");
    }
    let env = |v: &str| std::env::var_os(v).map(PathBuf::from).filter(|p| p.is_absolute());
    env(var).or_else(|| if cfg!(windows) { env(windows) } else { None }).unwrap_or_else(|| home.join(fallback)).join("atom")
}

fn xdg(var: &str, windows: &str, fallback: &str) -> PathBuf {
    xdg_in(&home(), var, windows, fallback)
}

pub fn config_dir() -> PathBuf {
    xdg("XDG_CONFIG_HOME", "APPDATA", ".config")
}

pub fn data_dir() -> PathBuf {
    xdg("XDG_DATA_HOME", "LOCALAPPDATA", ".local/share")
}

pub fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

pub fn config_path() -> PathBuf {
    config_dir().join("config.json")
}

/// The config file's object: empty when there is no file, an error when it isn't valid.
pub fn read_config(path: &Path) -> Res<Value> {
    let s = match fs::read_to_string(path) {
        Ok(s) => s,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(json!({})),
        Err(e) => return Err(format!("couldn't read {}: {e}", path.display())),
    };
    match serde_json::from_str::<Value>(&s) {
        Ok(Value::Object(mut o)) => {
            // Mods were called plugins.
            if let Some(on) = o.remove("plugins") {
                o.entry("mods").or_insert(on);
            }
            Ok(Value::Object(o))
        }
        Ok(_) => Err(format!("{} isn't a JSON object; fix it or move it away (it was left as it is)", path.display())),
        Err(e) => Err(format!("couldn't parse {}: {e}; fix it or move it away (it was left as it is)", path.display())),
    }
}

/// The saved config, or None when no provider is set up. A file without one
/// (only settings) uses `ANTHROPIC_API_KEY` from the environment.
pub fn try_load() -> Res<Option<Config>> {
    let path = config_path();
    let mut v = read_config(&path)?;
    match scratch_setting(&v) {
        Some(dir) => {
            let _ = SCRATCH.set(dir);
        }
        None if v["scratch_dir"].as_str().is_none_or(|s| s.trim().is_empty()) => {}
        None => return Err(format!("{}: \"scratch_dir\" must be an absolute path or start with ~/", path.display())),
    }
    if v["auth"].is_null() {
        let Ok(key) = std::env::var("ANTHROPIC_API_KEY") else { return Ok(None) };
        v["auth"] = "anthropic".into();
        v["api_key"] = key.into();
    }
    parse(&v).map(Some).ok_or_else(|| format!("{}: unknown \"auth\" {}; fix it or run `atom login`", path.display(), v["auth"]))
}

/// `try_load` for callers that go on without a config.
pub fn load() -> Option<Config> {
    try_load().unwrap_or_else(|e| {
        eprintln!("warning: {e}");
        None
    })
}

/// The `scratch_dir` this process started with; a change applies from the next start.
static SCRATCH: OnceLock<PathBuf> = OnceLock::new();

/// `scratch_dir` from the config, with `~` expanded. Only absolute paths count.
pub fn scratch_setting(raw: &Value) -> Option<PathBuf> {
    let s = raw["scratch_dir"].as_str()?.trim();
    let p = match s.strip_prefix('~') {
        Some("") => home(),
        Some(rest) if rest.starts_with(['/', '\\']) => home().join(&rest[1..]),
        _ => PathBuf::from(s),
    };
    p.is_absolute().then_some(p)
}

/// Where working files go: scratchpads, spilled output, command logs, fetched files.
pub fn scratch_root() -> PathBuf {
    if let Some(dir) = SCRATCH.get() {
        return dir.clone();
    }
    // Tests must not fill the user's data directory.
    if cfg!(test) { std::env::temp_dir().join("atom-test-scratch") } else { data_dir().join("scratch") }
}

/// The config for another provider: the same settings with its endpoint and key.
/// Explicit context sizes and provider-specific flags belong to the default
/// model/provider, so they are cleared unless explicitly set on the provider entry.
pub fn for_provider(raw: &Value, p: &Provider) -> Option<Config> {
    let mut v = raw.clone();
    let prev_oa = matches!(raw["auth"].as_str(), Some("openai" | "chatgpt"));
    let new_oa = p.auth.openai_wire();
    let o = v.as_object_mut()?;
    for k in ["context_window", "compact_at", "threads", "eager_tools", "fast", "fallbacks"] {
        o.remove(k);
    }
    if prev_oa != new_oa || new_oa {
        o.remove("max_tokens");
        o.remove("effort");
    }
    // Apply per-provider overrides from config.json's `providers.<name>` entry.
    if let Some(entry) = raw["providers"][&p.name].as_object() {
        for (k, val) in entry {
            if !matches!(k.as_str(), "auth" | "base_url" | "api_key") {
                o.insert(k.clone(), val.clone());
            }
        }
    }
    o.insert("auth".into(), p.auth.name().into());
    o.insert("base_url".into(), p.base_url.clone().into());
    o.insert("api_key".into(), p.api_key.clone().into());
    let mut cfg = parse(&v)?;
    // `p.api_key` is already resolved; don't re-expand literal keys starting with '$'.
    cfg.api_key = p.api_key.clone();
    Some(cfg)
}

fn parse(v: &Value) -> Option<Config> {
    let s = |k: &str| v[k].as_str().map(String::from);
    let auth = match s("auth")?.as_str() {
        "claude" => Auth::Claude,
        "anthropic" => Auth::Anthropic,
        "openai" => Auth::OpenAI,
        "google" => Auth::Google,
        "chatgpt" => Auth::ChatGpt,
        _ => return None,
    };
    let base_url = match auth {
        Auth::Claude => "https://api.anthropic.com".into(),
        Auth::Anthropic => s("base_url").unwrap_or_else(|| "https://api.anthropic.com".into()),
        Auth::OpenAI => {
            let url = s("base_url").unwrap_or_else(|| "https://api.openai.com/v1".into());
            let base = url.trim_end_matches('/');
            base.strip_suffix("/responses").unwrap_or(base).to_string()
        }
        Auth::Google => s("base_url").unwrap_or_else(|| ANTIGRAVITY_ENDPOINTS[0].into()),
        Auth::ChatGpt => s("base_url").unwrap_or_else(|| CHATGPT_BASE.into()),
    }
    .trim_end_matches('/')
    .to_string();
    let api_key = s("api_key").map(|k| resolve_key(&k)).unwrap_or_default();
    let oa = auth.openai_wire();
    // Anthropic-only extras stay off for other providers and proxies.
    let official = !oa && url_host(&base_url).eq_ignore_ascii_case("api.anthropic.com");
    let flag = |k: &str, d: bool| v[k].as_bool().unwrap_or(d);
    // `compact_at` is the only explicit budget: `context_window` states the
    // model's real window (a fact), so it must not switch auto-compaction off.
    let explicit = v["compact_at"].as_u64().filter(|n| *n > 0);
    // Optional ceiling on the derived compaction point (0 = none: the model's
    // real window is the only limit).
    let compact_cap = v["compact_cap"].as_u64().unwrap_or(0);
    let env = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
    // The environment wins over what is saved.
    let key = |k: &str, e: &str| env(e).or_else(|| s(k).map(|v| resolve_key(&v)).filter(|v| !v.is_empty()));
    let searx: Vec<String> = env("SEARXNG_URL")
        .into_iter()
        .chain(
            v["searx_url"]
                .as_str()
                .map(|u| vec![u.to_string()])
                .or_else(|| v["searx_url"].as_array().map(|a| a.iter().filter_map(|u| u.as_str().map(String::from)).collect()))
                .unwrap_or_default(),
        )
        .map(|u| u.trim_end_matches('/').to_string())
        .filter(|u| !u.is_empty())
        .collect();
    let search = Search {
        brave: key("brave_api_key", "BRAVE_API_KEY"),
        google_cse: match (key("google_cse_key", "GOOGLE_CSE_KEY"), key("google_cse_cx", "GOOGLE_CSE_CX")) {
            (Some(k), Some(cx)) => Some((k, cx)),
            _ => None,
        },
        tavily: key("tavily_api_key", "TAVILY_API_KEY"),
        searx,
    };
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
        compact_at: explicit.unwrap_or(0),
        compact_auto: explicit.is_none(),
        compact_cap,
        search,
        subagent_model: s("subagent_model"),
        model: s("model").unwrap_or_else(|| match auth {
            Auth::Google => DEFAULT_GOOGLE_MODEL.into(),
            Auth::ChatGpt => DEFAULT_CHATGPT_MODEL.into(),
            _ => DEFAULT_MODEL.into(),
        }),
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

fn backup_corrupt_config(path: &Path, raw: &str) {
    let mut bak = path.as_os_str().to_owned();
    bak.push(format!(".corrupt.{}", now_ms()));
    let bak = PathBuf::from(bak);
    match write_private(&bak, raw.as_bytes()) {
        Ok(()) => eprintln!("backed up unparseable config to {}", bak.display()),
        Err(e) => eprintln!("warning: couldn't back up {}: {e}", path.display()),
    }
}

/// `atom login`: pick a provider (found on this machine, a known service or
/// any endpoint), check it by listing its models, then make it the default or
/// add it next to the current one. The rest of config.json is kept.
pub fn login() -> Res<()> {
    let path = config_dir().join("config.json");
    let mut corrupt_raw: Option<String> = None;
    let mut cfg: Value = match fs::read_to_string(&path) {
        Ok(s) => match serde_json::from_str::<Value>(&s) {
            Ok(v) if v.is_object() => v,
            Ok(_) => {
                eprintln!("warning: {} is not a JSON object; will back it up before overwriting", path.display());
                corrupt_raw = Some(s);
                json!({})
            }
            Err(e) => {
                eprintln!("warning: couldn't parse {}: {e}; will back it up before overwriting", path.display());
                corrupt_raw = Some(s);
                json!({})
            }
        },
        Err(_) => json!({}),
    };
    let host = |b: &str| b.split("://").nth(1).unwrap_or(b).split('/').next().unwrap_or(b).to_string();
    let has_default = cfg["auth"].is_string();
    println!("atom login\n");
    if has_default {
        let via = if cfg["auth"] == "claude" { "Claude Code login".into() } else { host(cfg["base_url"].as_str().unwrap_or("")) };
        println!("current: {} via {via}", cfg["model"].as_str().unwrap_or("?"));
        if let Some(ps) = cfg["providers"].as_object().filter(|p| !p.is_empty()) {
            println!("also: {}", ps.keys().cloned().collect::<Vec<_>>().join(", "));
        }
        println!();
    }
    // (label, provider name, wire format, base url, key; None = ask)
    type Opt = (String, String, &'static str, String, Option<String>);
    let mut opts: Vec<Opt> = vec![];
    let found = crate::providers::discover(&home(), &|k| std::env::var(k).ok());
    if !found.is_empty() {
        println!("found on this machine:");
    }
    for p in found {
        let key = p.env_var.as_ref().map_or(p.api_key.clone(), |v| format!("${v}"));
        opts.push((format!("{} · {}", p.name, p.source), p.name, p.auth.name(), p.base_url, Some(key)));
        println!("  {:>2}) {}", opts.len(), opts.last().unwrap().0);
    }
    println!("services:");
    if !opts.iter().any(|o| o.1 == "chatgpt") {
        opts.push(("chatgpt · ChatGPT subscription (OpenAI sign-in, like Codex)".into(), "chatgpt".into(), "chatgpt", CHATGPT_BASE.into(), None));
        println!("  {:>2}) {}", opts.len(), opts.last().unwrap().0);
    }
    opts.push(("google · Antigravity subscription (Google sign-in)".into(), "google".into(), "google", crate::config::ANTIGRAVITY_ENDPOINTS[0].into(), None));
    println!("  {:>2}) {}", opts.len(), opts.last().unwrap().0);
    for &(name, auth, base) in crate::providers::ENDPOINTS.iter() {
        if opts.iter().any(|o| o.1 == name) {
            continue;
        }
        opts.push((format!("{name} · {}", host(base)), name.into(), auth.name(), base.into(), None));
        println!("  {:>2}) {}", opts.len(), opts.last().unwrap().0);
    }
    println!("other:");
    for (label, auth) in [
        ("OpenAI-compatible endpoint (any URL)", "openai"),
        ("OpenAI Responses (custom /v1/responses)", "responses"),
        ("Anthropic-compatible endpoint (any URL)", "anthropic"),
    ] {
        opts.push((label.into(), String::new(), auth, String::new(), None));
        println!("  {:>2}) {label}", opts.len());
    }
    let (_, mut name, auth, base, saved) = ask("\nchoice: ")?.parse::<usize>().ok().and_then(|n| opts.get(n.wrapping_sub(1))).ok_or("invalid choice")?.clone();
    if auth == "claude" && !claude_login_exists(&home()) {
        return Err("Claude Code isn't logged in on this machine; run `claude` first".into());
    }
    if auth == "google" {
        if !google_login_exists(&home()) {
            google_login()?;
        } else if agy_google_creds(&home()).is_some() {
            println!("using the Google sign-in from the Antigravity CLI (agy)");
        }
    }
    if auth == "chatgpt" {
        if chatgpt_login_exists(&home()) {
            println!("using the existing ChatGPT sign-in ({})", chatgpt_creds_path(&home()).map(|p| p.display().to_string()).unwrap_or_default());
        } else {
            chatgpt_login()?;
        }
    }
    let responses = auth == "responses";
    let auth = if responses { "openai" } else { auth };
    let mut p = json!({"auth": auth});
    if !matches!(auth, "claude" | "google" | "chatgpt") {
        let base = if responses { ask("Responses URL (ending in /v1 or /v1/responses): ")? } else if base.is_empty() { ask("base url: ")? } else { base };
        if base.is_empty() {
            return Err("base url is required".into());
        }
        let h = url_host(&base).to_ascii_lowercase();
        let local = h == "localhost" || h.starts_with("127.") || h == "[::1]" || h == "0.0.0.0";
        let key = match saved {
            Some(k) => k,
            None if local => String::new(),
            None => ask("api key (or $ENV_VAR to read it from the environment): ")?,
        };
        if name.is_empty() {
            name = short_name(&host(&base));
        }
        let base = base.trim_end_matches('/');
        p["base_url"] = if responses && !base.ends_with("/responses") { format!("{base}/responses").into() } else { base.into() };
        p["api_key"] = key.into();
    }
    // Check the credentials: list the models (and their context windows).
    let mut api = crate::api::Api::new(parse(&p).ok_or("invalid settings")?);
    let list = match api.models() {
        Ok(l) => {
            println!("✓ {} models", l.len());
            l
        }
        Err(e) => {
            println!("couldn't list models ({e}); saving anyway");
            vec![]
        }
    };
    if auth == "google" {
        println!("the Antigravity login serves only the models listed above; for other models add a provider with your own API key");
    }
    let as_default = !has_default || {
        let a = or(ask(&format!("make {name} the default, or add it next to the current one? [d/A] "))?, "a");
        a.starts_with(['d', 'D'])
    };
    if !as_default {
        let n = or(ask(&format!("name [{name}]: "))?, &name);
        cfg["providers"][n.as_str()] = p;
        if let Some(raw) = corrupt_raw.take() {
            backup_corrupt_config(&path, &raw);
        }
        save_config(&path, &cfg)?;
        println!("added {n}; its models are in /model (as plain names, or {n}:model)");
        return Ok(());
    }
    let model = pick_model(&list, match auth {
        "openai" => "",
        "google" => DEFAULT_GOOGLE_MODEL,
        "chatgpt" => DEFAULT_CHATGPT_MODEL,
        _ => DEFAULT_MODEL,
    })?;
    let ctx = list.iter().find(|m| m.id == model).and_then(|m| m.ctx).or_else(|| api.local_ctx(&model));
    let official = auth == "claude" || p["base_url"].as_str().is_some_and(|b| url_host(b).eq_ignore_ascii_case("api.anthropic.com"));
    // The old default stays usable as an extra provider.
    if has_default && (cfg["auth"] != p["auth"] || cfg["base_url"] != p["base_url"]) {
        {
            let old_name = if cfg["auth"] == "claude" { "claude".to_string() } else { short_name(&host(cfg["base_url"].as_str().unwrap_or(""))) };
            let keep = or(ask(&format!("keep the current default as provider {old_name}? [Y/n] "))?, "y");
            if keep.starts_with(['y', 'Y']) {
                let mut old = json!({"auth": cfg["auth"]});
                for k in ["base_url", "api_key"] {
                    if !cfg[k].is_null() {
                        old[k] = cfg[k].clone();
                    }
                }
                cfg["providers"][old_name.as_str()] = old;
            }
        }
    }
    let o = cfg.as_object_mut().ok_or("config.json isn't an object")?;
    for k in ["auth", "base_url", "api_key", "model", "context_window", "compact_at"] {
        o.remove(k);
    }
    for (k, v) in p.as_object().into_iter().flatten() {
        o.insert(k.clone(), v.clone());
    }
    o.insert("model".into(), model.into());
    if ctx.is_none() && !official {
        let w = or(ask("context window in tokens [128000]: ")?, "128000");
        o.insert("context_window".into(), w.parse::<u64>().map_err(|_| "context window must be a number")?.into());
    }
    if let Some(ps) = o.get_mut("providers").and_then(Value::as_object_mut) {
        ps.remove(&name);
    }
    if let Some(raw) = corrupt_raw.take() {
        backup_corrupt_config(&path, &raw);
    }
    save_config(&path, &cfg)?;
    println!("saved {}", path.display());
    Ok(())
}

/// A provider name from a host: "api.overspend1.xyz" → "overspend1",
/// "localhost:1234" or an IP → "local".
fn short_name(host: &str) -> String {
    let h = url_host(host);
    let ip = h.trim_start_matches('[').trim_end_matches(']');
    if h.eq_ignore_ascii_case("localhost") || ip.parse::<std::net::IpAddr>().is_ok() {
        return "local".into();
    }
    let parts: Vec<&str> = h.split('.').collect();
    parts.get(parts.len().saturating_sub(2)).filter(|p| !p.is_empty()).unwrap_or(&"custom").to_string()
}

pub fn save_config(path: &Path, v: &Value) -> Res<()> {
    if let Some(d) = path.parent() {
        fs::create_dir_all(d).map_err(|e| e.to_string())?;
    }
    let body = serde_json::to_string_pretty(v).map_err(|e| format!("serialize config: {e}"))?;
    write_private(path, body.as_bytes()).map_err(|e| format!("{}: {e}", path.display()))
}

fn claude_creds() -> PathBuf {
    home().join(".claude/.credentials.json")
}

/// Where Claude Code keeps its login on macOS.
const KEYCHAIN: &str = "Claude Code-credentials";

fn keychain(args: &[&str]) -> Option<String> {
    let o = Command::new("security").args(args).output().ok()?;
    o.status.success().then(|| String::from_utf8_lossy(&o.stdout).trim().to_string())
}

/// Write to macOS keychain via `security -i` stdin so the JSON secret doesn't
/// appear in `ps` argv, falling back to `-w` if `-i` fails.
fn keychain_set(user: &str, secret: &str) -> bool {
    use std::fmt::Write as _;
    let esc = |s: &str| {
        s.replace(['\r', '\n', '\0'], "")
            .replace('\\', "\\\\")
            .replace('"', "\\\"")
    };
    let mut hex = String::with_capacity(secret.len() * 2);
    for &b in secret.as_bytes() {
        let _ = write!(hex, "{b:02x}");
    }
    let line = format!("add-generic-password -U -s \"{KEYCHAIN}\" -a \"{}\" -X {hex}\n", esc(user));
    let via_stdin = Command::new("security")
        .arg("-i")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .ok()
        .and_then(|mut child| {
            let wrote = child
                .stdin
                .take()
                .is_some_and(|mut stdin| stdin.write_all(line.as_bytes()).is_ok());
            let o = child.wait_with_output().ok()?;
            Some(
                wrote
                    && o.status.success()
                    && !String::from_utf8_lossy(&o.stderr).contains("security:")
                    && o.stderr.is_empty(),
            )
        })
        .unwrap_or(false);
    if via_stdin {
        return true;
    }
    keychain(&["add-generic-password", "-U", "-s", KEYCHAIN, "-a", user, "-w", secret]).is_some()
}

/// Claude Code's credentials: a file on Linux and Windows, the login
/// keychain on macOS (or a file there too, with older versions).
fn read_claude_creds() -> Res<String> {
    let path = claude_creds();
    match fs::read_to_string(&path) {
        Ok(s) => Ok(s),
        Err(e) if cfg!(target_os = "macos") => keychain(&["find-generic-password", "-s", KEYCHAIN, "-w"]).ok_or_else(|| format!("{}: {e}, and no \"{KEYCHAIN}\" keychain item", path.display())),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

/// Rotated tokens go back where Claude Code reads them, so it stays logged in.
fn write_claude_creds(s: &str) -> Res<()> {
    let path = claude_creds();
    if path.exists() || !cfg!(target_os = "macos") {
        if let Some(d) = path.parent() {
            let _ = fs::create_dir_all(d);
        }
        return write_private(&path, s.as_bytes()).map_err(|e| format!("{}: {e}", path.display()));
    }
    let user = std::env::var("USER").unwrap_or_default();
    if keychain_set(&user, s) {
        Ok(())
    } else {
        Err("couldn't update the keychain".into())
    }
}

/// Claude Code is logged in on this machine.
pub fn claude_login_exists(home: &Path) -> bool {
    home.join(".claude/.credentials.json").exists() || (cfg!(target_os = "macos") && keychain(&["find-generic-password", "-s", KEYCHAIN]).is_some())
}

fn token_cache() -> &'static Mutex<Option<(String, u64)>> {
    CLAUDE_TOKEN.get_or_init(|| Mutex::new(None))
}

fn refresh_mutex() -> &'static Mutex<()> {
    CLAUDE_REFRESH_LOCK.get_or_init(|| Mutex::new(()))
}

fn rejected_token() -> &'static Mutex<Option<String>> {
    CLAUDE_REJECTED_TOKEN.get_or_init(|| Mutex::new(None))
}

/// Clear the in-memory cached Claude OAuth token so the next request reloads
/// credentials from disk and refreshes if the previous token was rejected (401).
/// When `failed` is `Some(tok)`, only evicts and marks rejected if `tok` is
/// still the cached token (so a late 401 never evicts/blacklists a newer token
/// already refreshed by another thread).
pub fn invalidate_claude_token(failed: Option<&str>) {
    let prev = {
        let mut g = token_cache().lock().unwrap_or_else(|e| e.into_inner());
        if failed.is_none() || g.as_ref().is_some_and(|(t, _)| Some(t.as_str()) == failed) {
            g.take().map(|(t, _)| t)
        } else {
            None
        }
    };
    if let Some(t) = prev {
        let mut r = rejected_token().lock().unwrap_or_else(|e| e.into_inner());
        *r = Some(t);
    }
}

/// Cross-process atomic lockfile guard (`create_new`, >30s stale lock expiry).
struct FileLock {
    path: PathBuf,
}

impl FileLock {
    fn acquire(path: &Path) -> Option<Self> {
        if let Some(p) = path.parent() {
            let _ = fs::create_dir_all(p);
        }
        for _ in 0..200 {
            match fs::OpenOptions::new().write(true).create_new(true).open(path) {
                Ok(mut f) => {
                    let _ = writeln!(f, "{} {}", std::process::id(), now_ms());
                    return Some(Self { path: path.to_path_buf() });
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                    let stale = fs::metadata(path)
                        .and_then(|m| m.modified())
                        .ok()
                        .and_then(|m| m.elapsed().ok())
                        .is_some_and(|age| age > Duration::from_secs(30));
                    if stale {
                        let _ = fs::remove_file(path);
                        continue;
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
                Err(_) => return None,
            }
        }
        None
    }
}

impl Drop for FileLock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

fn claude_lock_path() -> PathBuf {
    let creds = claude_creds();
    if let Some(dir) = creds.parent().filter(|d| d.exists() || !cfg!(target_os = "macos")) {
        dir.join(".credentials.atom.lock")
    } else {
        config_dir().join(".credentials.atom.lock")
    }
}

fn is_rejected(tok: &str) -> bool {
    rejected_token().lock().unwrap_or_else(|e| e.into_inner()).as_deref() == Some(tok)
}

fn store_token(cache: &mut Option<(String, u64)>, tok: String, exp: u64) -> String {
    {
        let mut r = rejected_token().lock().unwrap_or_else(|e| e.into_inner());
        if r.as_deref() != Some(tok.as_str()) {
            *r = None;
        }
    }
    {
        let mut g = token_cache().lock().unwrap_or_else(|e| e.into_inner());
        *g = Some((tok.clone(), exp));
    }
    *cache = Some((tok.clone(), exp));
    tok
}

/// Current Claude Code OAuth access token; serialized across threads and
/// processes so parallel subagents never race on single-use refresh tokens.
pub fn claude_token(cache: &mut Option<(String, u64)>) -> Res<String> {
    let now = now_ms();
    {
        let g = token_cache().lock().unwrap_or_else(|e| e.into_inner());
        if let Some((t, exp)) = g.as_ref() {
            if *exp > now + 60_000 {
                *cache = Some((t.clone(), *exp));
                return Ok(t.clone());
            }
        }
    }

    let _guard = refresh_mutex().lock().unwrap_or_else(|e| e.into_inner());
    let now = now_ms();
    {
        let g = token_cache().lock().unwrap_or_else(|e| e.into_inner());
        if let Some((t, exp)) = g.as_ref() {
            if *exp > now + 60_000 {
                *cache = Some((t.clone(), *exp));
                return Ok(t.clone());
            }
        }
    }

    // Fast path: credentials file already has a fresh, non-rejected token.
    let raw = read_claude_creds()?;
    let v: Value = serde_json::from_str(&raw).map_err(|e| format!("Claude credentials: {e}"))?;
    let o = &v["claudeAiOauth"];
    let tok = o["accessToken"].as_str().ok_or("no claudeAiOauth.accessToken in credentials")?.to_string();
    let exp = o["expiresAt"].as_u64().unwrap_or(0);
    if exp > now + 60_000 && !is_rejected(&tok) {
        return Ok(store_token(cache, tok, exp));
    }

    // Cross-process critical section: acquire lockfile, then re-read credentials
    // in case another atom or claude process already refreshed them.
    let _file_lock = FileLock::acquire(&claude_lock_path());
    let now = now_ms();
    let raw = read_claude_creds()?;
    let mut v: Value = serde_json::from_str(&raw).map_err(|e| format!("Claude credentials: {e}"))?;
    let o = &v["claudeAiOauth"];
    let tok = o["accessToken"].as_str().ok_or("no claudeAiOauth.accessToken in credentials")?.to_string();
    let exp = o["expiresAt"].as_u64().unwrap_or(0);
    if exp > now + 60_000 && !is_rejected(&tok) {
        return Ok(store_token(cache, tok, exp));
    }

    let rt = o["refreshToken"].as_str().ok_or("Claude token expired; run `claude` to refresh it")?;
    let body = json!({"grant_type": "refresh_token", "refresh_token": rt, "client_id": CLAUDE_CLIENT_ID}).to_string();
    let mut last = String::new();
    for url in CLAUDE_REFRESH_URLS {
        let r = match crate::api::shared_http()
            .post(url)
            .timeout(Duration::from_secs(20))
            .set("content-type", "application/json")
            .send_string(&body)
        {
            Ok(r) => r,
            Err(e) => {
                last = e.to_string();
                continue;
            }
        };
        let j: Value = serde_json::from_reader(r.into_reader()).map_err(|e| e.to_string())?;
        let at = j["access_token"].as_str().ok_or("token refresh: no access_token")?.to_string();
        let exp = now_ms() + j["expires_in"].as_u64().unwrap_or(3600) * 1000;
        let o = v["claudeAiOauth"].as_object_mut().ok_or("bad credentials file")?;
        o.insert("accessToken".into(), at.clone().into());
        o.insert("expiresAt".into(), exp.into());
        if let Some(r) = j["refresh_token"].as_str() {
            o.insert("refreshToken".into(), r.into());
        }
        write_claude_creds(&v.to_string())?;
        return Ok(store_token(cache, at, exp));
    }
    Err(format!("Claude token refresh failed ({last}); run `claude` once to refresh it"))
}

// ---- Google Antigravity subscription login ---------------------------------

fn google_creds_path() -> PathBuf {
    config_dir().join("google.json")
}

/// The `agy` (Antigravity CLI) login on this machine: atom reuses it the way
/// it reuses Claude Code's credentials, so signing in once is enough.
///
/// `agy` keeps its tokens in the Secret Service on Linux and the Keychain on
/// macOS (the same JSON either way), and falls back to a file when the keyring
/// is locked.
fn agy_secret_json() -> Option<Value> {
    let out = if cfg!(target_os = "macos") {
        Command::new("security").args(["find-generic-password", "-s", "gemini", "-a", "antigravity", "-w"]).output().ok()?
    } else if cfg!(windows) {
        return None;
    } else {
        Command::new("secret-tool").args(["lookup", "service", "gemini", "username", "antigravity"]).output().ok()?
    };
    if !out.status.success() {
        return None;
    }
    serde_json::from_slice(&out.stdout).ok()
}

fn agy_file_json(home: &Path) -> Option<Value> {
    let dir = home.join(".gemini");
    [
        dir.join("antigravity-cli/oauth_creds.json"),
        dir.join("antigravity-cli/creds.json"),
        dir.join("oauth_creds.json"),
    ]
    .into_iter()
    .find_map(|p| fs::read_to_string(p).ok().and_then(|s| serde_json::from_str::<Value>(&s).ok()))
}

/// atom's credential shape from `agy`'s: the keyring keeps
/// `{token: {access_token, refresh_token, expiry}, id_token_email}`, the file
/// fallback the Gemini CLI's flat `oauth_creds.json`.
fn google_from_agy(v: &Value) -> Option<Value> {
    let (tok, email) = match v["token"].as_object() {
        Some(_) => (&v["token"], v["id_token_email"].as_str().unwrap_or("")),
        None => (v, ""),
    };
    let refresh = tok["refresh_token"].as_str().filter(|t| !t.is_empty())?;
    // `expiry_date` is epoch ms; `agy`'s RFC 3339 `expiry` stays unknown so the
    // first request refreshes instead of guessing a timezone.
    let exp = tok["expiry_date"].as_u64().unwrap_or(0);
    Some(json!({
        "refresh_token": refresh,
        "access_token": tok["access_token"].as_str().unwrap_or(""),
        "expires_at": exp,
        "email": email,
    }))
}

/// The Antigravity CLI login, when `agy` is signed in on this machine.
pub fn agy_google_creds(home: &Path) -> Option<Value> {
    // A home that isn't this user's (tests) must not pick up the real login.
    let keyring = (home == crate::config::home()).then(agy_secret_json).flatten();
    keyring.or_else(|| agy_file_json(home)).and_then(|v| google_from_agy(&v))
}

fn google_local_creds(home: &Path) -> Option<Value> {
    let path = xdg_in(home, "XDG_CONFIG_HOME", "APPDATA", ".config").join("google.json");
    fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .filter(|v| v["refresh_token"].as_str().is_some_and(|t| !t.is_empty()))
}

/// Adopt the `agy` login as atom's own credentials file.
fn adopt_agy_creds(home: &Path, dest: &Path) -> Res<bool> {
    let Some(creds) = agy_google_creds(home) else {
        return Ok(false);
    };
    if let Some(d) = dest.parent() {
        fs::create_dir_all(d).map_err(|e| e.to_string())?;
    }
    write_private(dest, creds.to_string().as_bytes()).map_err(|e| format!("{}: {e}", dest.display()))?;
    Ok(true)
}

/// Google Antigravity is signed in for this home directory: atom's own login,
/// or the Antigravity CLI's (`agy`).
pub fn google_login_exists(home: &Path) -> bool {
    google_local_creds(home).is_some() || agy_google_creds(home).is_some()
}

fn read_google_creds() -> Res<Value> {
    let path = google_creds_path();
    if let Some(v) = google_local_creds(&home()) {
        return Ok(v);
    }
    // First use with `agy` already signed in: adopt its login silently.
    adopt_agy_creds(&home(), &path)?;
    if let Some(v) = google_local_creds(&home()) {
        return Ok(v);
    }
    let s = fs::read_to_string(&path).map_err(|e| {
        format!("{}", path.display()) + &format!(": {e}; sign in with `agy login`, or run `atom login` and pick Google Antigravity")
    })?;
    serde_json::from_str(&s).map_err(|e| format!("{}: {e}", path.display()))
}

fn write_google_creds(v: &Value) -> Res<()> {
    let path = google_creds_path();
    if let Some(d) = path.parent() {
        fs::create_dir_all(d).map_err(|e| e.to_string())?;
    }
    write_private(&path, v.to_string().as_bytes()).map_err(|e| format!("{}: {e}", path.display()))
}

fn google_token_cache() -> &'static Mutex<Option<(String, u64)>> {
    GOOGLE_TOKEN.get_or_init(|| Mutex::new(None))
}

fn google_refresh_mutex() -> &'static Mutex<()> {
    GOOGLE_REFRESH_LOCK.get_or_init(|| Mutex::new(()))
}

fn google_rejected() -> &'static Mutex<Option<String>> {
    GOOGLE_REJECTED_TOKEN.get_or_init(|| Mutex::new(None))
}

fn store_google_token(cache: &mut Option<(String, u64)>, tok: String, exp: u64) -> String {
    {
        let mut r = google_rejected().lock().unwrap_or_else(|e| e.into_inner());
        if r.as_deref() != Some(tok.as_str()) {
            *r = None;
        }
    }
    *google_token_cache().lock().unwrap_or_else(|e| e.into_inner()) = Some((tok.clone(), exp));
    *cache = Some((tok.clone(), exp));
    tok
}

/// Clear the cached Antigravity access token after a 401 so the next request
/// refreshes it. With `failed = Some(tok)`, only if it is still the cached one.
pub fn invalidate_google_token(failed: Option<&str>) {
    let prev = {
        let mut g = google_token_cache().lock().unwrap_or_else(|e| e.into_inner());
        if failed.is_none() || g.as_ref().is_some_and(|(t, _)| Some(t.as_str()) == failed) {
            g.take().map(|(t, _)| t)
        } else {
            None
        }
    };
    if let Some(t) = prev {
        *google_rejected().lock().unwrap_or_else(|e| e.into_inner()) = Some(t);
    }
}

/// Current Antigravity access token from the Google login, refreshed when it
/// is about to expire. Serialized across threads and processes so parallel
/// requests never race on the same refresh token.
pub fn google_token(cache: &mut Option<(String, u64)>) -> Res<String> {
    let now = now_ms();
    {
        let g = google_token_cache().lock().unwrap_or_else(|e| e.into_inner());
        if let Some((t, exp)) = g.as_ref() {
            if *exp > now + 60_000 {
                *cache = Some((t.clone(), *exp));
                return Ok(t.clone());
            }
        }
    }

    let _guard = google_refresh_mutex().lock().unwrap_or_else(|e| e.into_inner());
    let now = now_ms();
    {
        let g = google_token_cache().lock().unwrap_or_else(|e| e.into_inner());
        if let Some((t, exp)) = g.as_ref() {
            if *exp > now + 60_000 {
                *cache = Some((t.clone(), *exp));
                return Ok(t.clone());
            }
        }
    }

    let raw = read_google_creds()?;
    let tok = raw["access_token"].as_str().unwrap_or("").to_string();
    let exp = raw["expires_at"].as_u64().unwrap_or(0);
    let rejected = google_rejected().lock().unwrap_or_else(|e| e.into_inner()).as_deref() == Some(tok.as_str());
    if !tok.is_empty() && exp > now + 60_000 && !rejected {
        return Ok(store_google_token(cache, tok, exp));
    }

    // Cross-process critical section: another atom may already have refreshed.
    let _file_lock = FileLock::acquire(&config_dir().join(".google.atom.lock"));
    let now = now_ms();
    let raw = read_google_creds()?;
    let tok = raw["access_token"].as_str().unwrap_or("").to_string();
    let exp = raw["expires_at"].as_u64().unwrap_or(0);
    let rejected = google_rejected().lock().unwrap_or_else(|e| e.into_inner()).as_deref() == Some(tok.as_str());
    if !tok.is_empty() && exp > now + 60_000 && !rejected {
        return Ok(store_google_token(cache, tok, exp));
    }
    let rt = raw["refresh_token"]
        .as_str()
        .filter(|t| !t.is_empty())
        .ok_or("not signed in to Google Antigravity; run `atom login`")?;
    let body = format!(
        "grant_type=refresh_token&refresh_token={}&client_id={}&client_secret={}",
        form_encode(rt),
        form_encode(GOOGLE_CLIENT_ID),
        form_encode(GOOGLE_CLIENT_SECRET)
    );
    let j = google_post(GOOGLE_TOKEN_URL, &body)?;
    let at = j["access_token"].as_str().ok_or("Google token refresh: no access_token")?.to_string();
    let exp = now_ms() + j["expires_in"].as_u64().unwrap_or(3600) * 1000;
    let mut v = raw;
    v["access_token"] = at.clone().into();
    v["expires_at"] = exp.into();
    if let Some(r) = j["refresh_token"].as_str().filter(|r| !r.is_empty()) {
        v["refresh_token"] = r.into();
    }
    write_google_creds(&v)?;
    Ok(store_google_token(cache, at, exp))
}

/// Antigravity project id for requests, discovered from `loadCodeAssist` at
/// login and cached in the credentials file.
pub fn google_project() -> Res<String> {
    {
        let g = GOOGLE_PROJECT_CACHE.get_or_init(|| Mutex::new(String::new()));
        let g = g.lock().unwrap_or_else(|e| e.into_inner());
        if !g.is_empty() {
            return Ok(g.clone());
        }
    }
    let mut v = read_google_creds()?;
    let mut project = v["project_id"].as_str().unwrap_or("").to_string();
    if project.is_empty() {
        let mut cache = None;
        let tok = google_token(&mut cache)?;
        project = load_code_assist(&tok).unwrap_or_default();
        if project.is_empty() {
            return Err("couldn't find your Antigravity project; run `atom login` again".into());
        }
        v["project_id"] = project.clone().into();
        write_google_creds(&v)?;
    }
    *GOOGLE_PROJECT_CACHE.get_or_init(|| Mutex::new(String::new())).lock().unwrap_or_else(|e| e.into_inner()) = project.clone();
    Ok(project)
}

/// Model ids the Antigravity CLI reports (`agy models`), which is where the
/// live list comes from; empty when the CLI isn't installed.
pub fn agy_models() -> &'static [String] {
    static M: OnceLock<Vec<String>> = OnceLock::new();
    M.get_or_init(|| {
        let out = Command::new("agy").arg("models").output().ok().filter(|o| o.status.success());
        out.map(|o| parse_agy_models(&String::from_utf8_lossy(&o.stdout))).unwrap_or_default()
    })
}

/// `agy models` prints `<id>\t<label>` per line after a progress line.
fn parse_agy_models(s: &str) -> Vec<String> {
    s.lines()
        .filter_map(|l| l.split_once('\t').map(|(id, _)| id.trim()))
        .filter(|id| !id.is_empty() && id.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')))
        .map(String::from)
        .collect()
}

/// The Antigravity CLI's version, which the API checks: an old user-agent is
/// answered with "this version is no longer supported". Read from `agy` so it
/// tracks whatever is installed.
fn antigravity_version() -> &'static str {
    static V: OnceLock<String> = OnceLock::new();
    V.get_or_init(|| {
        let from_agy = Command::new("agy")
            .arg("--version")
            .output()
            .ok()
            .filter(|o| o.status.success())
            .and_then(|o| String::from_utf8_lossy(&o.stdout).split_whitespace().next().map(|v| v.trim_start_matches('v').to_string()))
            .filter(|v| v.chars().next().is_some_and(|c| c.is_ascii_digit()));
        from_agy.unwrap_or_else(|| ANTIGRAVITY_VERSION.to_string())
    })
}

/// Headers the Antigravity API expects on every call. The user-agent must be the
/// CLI's own shape (`antigravity/cli/<version> (aidev_client; os_type=…; …)`):
/// anything else is answered with a version error or `429 RESOURCE_EXHAUSTED`.
pub fn antigravity_headers(access: &str) -> Vec<(&'static str, String)> {
    let os = match std::env::consts::OS {
        "macos" => "darwin",
        "windows" => "windows",
        _ => "linux",
    };
    let arch = match std::env::consts::ARCH {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        "x86" => "386",
        other => other,
    };
    vec![
        ("authorization", format!("Bearer {access}")),
        (
            "user-agent",
            format!(
                "antigravity/cli/{} (aidev_client; os_type={os}; arch={arch}; cl={ANTIGRAVITY_CLIENT}; auth_method=consumer)",
                antigravity_version()
            ),
        ),
        ("x-goog-api-client", "google-cloud-sdk vscode_cloudshelleditor/0.1".into()),
        ("client-metadata", format!("{{\"ideType\":\"ANTIGRAVITY\",\"platform\":\"{}\",\"pluginType\":\"GEMINI\"}}", match os {
            "darwin" => "MACOS",
            "windows" => "WINDOWS",
            _ => "LINUX",
        })),
    ]
}

fn form_encode(s: &str) -> String {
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

fn form_decode(s: &str) -> String {
    let b = s.as_bytes();
    let hex = |c: u8| (c as char).to_digit(16).map(|d| d as u8);
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < b.len() => match (hex(b[i + 1]), hex(b[i + 2])) {
                (Some(h), Some(l)) => {
                    out.push(h * 16 + l);
                    i += 3;
                }
                _ => {
                    out.push(b'%');
                    i += 1;
                }
            },
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn google_post(url: &str, form: &str) -> Res<Value> {
    let r = crate::api::shared_http()
        .post(url)
        .timeout(Duration::from_secs(30))
        .set("content-type", "application/x-www-form-urlencoded")
        .send_string(form)
        .map_err(|e| match e {
            crate::http::Error::Status(c, r) => {
                let body = r.into_string().unwrap_or_default();
                let msg = serde_json::from_str::<Value>(&body).ok().and_then(|v| v["error_description"].as_str().map(String::from)).unwrap_or(body);
                format!("HTTP {c}: {msg}")
            }
            e => e.to_string(),
        })?;
    serde_json::from_reader(r.into_reader()).map_err(|e| format!("token response: {e}"))
}

fn b64url(data: &[u8]) -> String {
    crate::media::base64(data).trim_end_matches('=').replace('+', "-").replace('/', "_")
}

/// PKCE verifier and its S256 challenge.
fn pkce_pair() -> (String, String) {
    use ring::rand::{SecureRandom, SystemRandom};
    let mut buf = [0u8; 32];
    SystemRandom::new().fill(&mut buf).expect("system randomness");
    let verifier = b64url(&buf);
    let digest = ring::digest::digest(&ring::digest::SHA256, verifier.as_bytes());
    (verifier, b64url(digest.as_ref()))
}

fn google_auth_url(challenge: &str, state: &str) -> String {
    format!(
        "{GOOGLE_AUTH_URL}?client_id={}&response_type=code&redirect_uri={}&scope={}&code_challenge={challenge}&code_challenge_method=S256&state={state}&access_type=offline&prompt=consent",
        form_encode(GOOGLE_CLIENT_ID),
        form_encode(GOOGLE_REDIRECT_URI),
        form_encode(&GOOGLE_SCOPES.join(" ")),
    )
}

fn open_browser(url: &str) -> bool {
    let (prog, args): (&str, Vec<&str>) = if cfg!(target_os = "macos") {
        ("open", vec![url])
    } else if cfg!(windows) {
        // Not `cmd /c start`: cmd splits an unquoted URL at every `&`, so the
        // browser got a truncated sign-in link and login waited for 5 minutes.
        ("rundll32", vec!["url.dll,FileProtocolHandler", url])
    } else {
        ("xdg-open", vec![url])
    };
    crate::tools::start_aside(Command::new(prog).args(&args))
}

/// Pull `code` (or `error`) out of an OAuth redirect URL, or accept a bare code.
fn oauth_code(input: &str) -> Result<String, String> {
    let s = input.trim();
    let query = s.split_once('?').map_or(s, |(_, q)| q);
    let mut code = String::new();
    let mut error = String::new();
    for kv in query.split(['&', '#']) {
        let Some((k, v)) = kv.split_once('=') else { continue };
        match k {
            "code" => code = form_decode(v),
            "error" => error = form_decode(v),
            _ => {}
        }
    }
    if !error.is_empty() {
        return Err(format!("sign-in failed: {error}"));
    }
    if !code.is_empty() {
        return Ok(code);
    }
    if s.is_empty() || s.contains(' ') || s.contains("://") || s.contains('/') {
        return Err("no authorization code in that input".into());
    }
    Ok(s.to_string())
}

/// One-shot local HTTP server for the OAuth redirect, on the fixed callback
/// port the Google client is registered with. Returns `None` when the port is
/// taken (then the user pastes the redirect URL instead).
fn callback_listener(port: u16) -> Option<std::sync::mpsc::Receiver<String>> {
    use std::io::{Read, Write as _};
    use std::net::TcpListener;
    let listener = TcpListener::bind(("127.0.0.1", port)).ok()?;
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let deadline = std::time::Instant::now() + Duration::from_secs(300);
        let _ = listener.set_nonblocking(true);
        while std::time::Instant::now() < deadline {
            match listener.accept() {
                Ok((mut s, _)) => {
                    // Windows sockets inherit the listener's non-blocking mode, so the read
                    // would return WouldBlock at once and drop the redirect with the code.
                    let _ = s.set_nonblocking(false);
                    let _ = s.set_read_timeout(Some(Duration::from_secs(5)));
                    let mut buf = [0u8; 8192];
                    let n = s.read(&mut buf).unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]).into_owned();
                    let path = req.lines().next().and_then(|l| l.split_whitespace().nth(1)).unwrap_or("").to_string();
                    let body = if path.contains("code=") {
                        "<html><body><h3>Signed in to atom.</h3>You can close this window.</body></html>"
                    } else {
                        "<html><body><h3>Waiting for the sign-in to finish…</h3></body></html>"
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = s.write_all(resp.as_bytes());
                    if path.contains("code=") || path.contains("error=") {
                        let _ = tx.send(path);
                        return;
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => std::thread::sleep(Duration::from_millis(100)),
                Err(_) => break,
            }
        }
    });
    Some(rx)
}

fn wait_for_code(rx: Option<std::sync::mpsc::Receiver<String>>, port: u16) -> Res<String> {
    match rx {
        Some(rx) => {
            println!("waiting for the browser to finish sign-in…");
            match rx.recv_timeout(Duration::from_secs(300)) {
                Ok(url) => oauth_code(&url),
                Err(_) => Err("timed out waiting for the browser sign-in".into()),
            }
        }
        None => {
            let hint = format!(
                "open the URL above in a browser. If it is on another machine, forward the callback first: ssh -L {port}:localhost:{port} <this-host>"
            );
            println!("{hint}");
            oauth_code(&ask("paste the full redirect URL (or just the code): ")?)
        }
    }
}

fn google_email(access: &str) -> Option<String> {
    let r = crate::api::shared_http()
        .get(GOOGLE_USERINFO_URL)
        .timeout(Duration::from_secs(15))
        .set("authorization", &format!("Bearer {access}"))
        .call()
        .ok()?;
    let v: Value = serde_json::from_reader(r.into_reader()).ok()?;
    v["email"].as_str().map(String::from)
}

/// The Antigravity project id tied to this Google account.
fn load_code_assist(access: &str) -> Res<String> {
    let body = json!({"metadata": {"ideType": "IDE_UNSPECIFIED", "platform": "PLATFORM_UNSPECIFIED", "pluginType": "GEMINI"}}).to_string();
    let mut last = String::new();
    for base in ANTIGRAVITY_ENDPOINTS {
        let mut req = crate::api::shared_http()
            .post(&format!("{base}/v1internal:loadCodeAssist"))
            .timeout(Duration::from_secs(20))
            .set("content-type", "application/json");
        for (k, v) in antigravity_headers(access) {
            req = req.set(k, &v);
        }
        let r = match req.send_string(&body) {
            Ok(r) => r,
            Err(crate::http::Error::Status(c, r)) => {
                last = format!("HTTP {c}: {}", r.into_string().unwrap_or_default().chars().take(300).collect::<String>());
                continue;
            }
            Err(e) => {
                last = e.to_string();
                continue;
            }
        };
        let v: Value = serde_json::from_reader(r.into_reader()).map_err(|e| e.to_string())?;
        let p = &v["cloudaicompanionProject"];
        let id = p.as_str().or(p["id"].as_str()).unwrap_or("");
        if !id.is_empty() {
            return Ok(id.to_string());
        }
        last = "no cloudaicompanionProject in response".into();
    }
    Err(format!("Antigravity project lookup failed ({last})"))
}

/// `atom login` → Google: browser OAuth with PKCE, then store the refresh
/// token, access token and Antigravity project id.
pub fn google_login() -> Res<()> {
    // `agy` is already signed in: reuse it, like Claude Code's login.
    if adopt_agy_creds(&home(), &google_creds_path())? {
        let email = google_local_creds(&home()).and_then(|v| v["email"].as_str().map(String::from)).unwrap_or_default();
        match email.is_empty() {
            true => println!("✓ using the Antigravity CLI (agy) login"),
            false => println!("✓ using the Antigravity CLI (agy) login as {email}"),
        }
        return Ok(());
    }
    let (verifier, challenge) = pkce_pair();
    let state = b64url(json!({"verifier": verifier, "projectId": ""}).to_string().as_bytes());
    let url = google_auth_url(&challenge, &state);
    println!("\nSign in with the Google account that has Antigravity:\n\n{url}\n");
    if !open_browser(&url) {
        println!("(couldn't open a browser here)");
    }
    let code = wait_for_code(callback_listener(GOOGLE_CALLBACK_PORT), GOOGLE_CALLBACK_PORT)?;
    let form = format!(
        "grant_type=authorization_code&code={}&redirect_uri={}&client_id={}&client_secret={}&code_verifier={}",
        form_encode(&code),
        form_encode(GOOGLE_REDIRECT_URI),
        form_encode(GOOGLE_CLIENT_ID),
        form_encode(GOOGLE_CLIENT_SECRET),
        form_encode(&verifier)
    );
    let j = google_post(GOOGLE_TOKEN_URL, &form).map_err(|e| format!("Google sign-in failed: {e}"))?;
    let access = j["access_token"].as_str().ok_or("Google token response: no access_token")?.to_string();
    let refresh = j["refresh_token"]
        .as_str()
        .filter(|t| !t.is_empty())
        .ok_or("Google returned no refresh token; remove atom's access at myaccount.google.com and sign in again")?
        .to_string();
    let exp = now_ms() + j["expires_in"].as_u64().unwrap_or(3600) * 1000;
    let email = google_email(&access).unwrap_or_default();
    let project = load_code_assist(&access).unwrap_or_default();
    if project.is_empty() {
        println!("warning: couldn't find your Antigravity project yet; it will be looked up on first use");
    }
    write_google_creds(&json!({
        "refresh_token": refresh,
        "access_token": access,
        "expires_at": exp,
        "project_id": project,
        "email": email,
    }))?;
    let mut cache = None;
    let _ = store_google_token(&mut cache, access, exp);
    *GOOGLE_PROJECT_CACHE.get_or_init(|| Mutex::new(String::new())).lock().unwrap_or_else(|e| e.into_inner()) = project;
    match email.is_empty() {
        true => println!("✓ signed in to Google Antigravity"),
        false => println!("✓ signed in to Google Antigravity as {email}"),
    }
    Ok(())
}

// ---- ChatGPT subscription (OpenAI OAuth, the Codex CLI's client) ----

/// Codex CLI's home: $CODEX_HOME, else ~/.codex. A home that isn't this
/// user's (tests) ignores $CODEX_HOME so it can't pick up the real login.
fn codex_home(home: &Path) -> PathBuf {
    let env = std::env::var_os("CODEX_HOME").filter(|v| !v.is_empty() && home == crate::config::home());
    env.map(PathBuf::from).unwrap_or_else(|| home.join(".codex"))
}

/// The JSON claims of a JWT (unverified: only read for expiry and account id).
fn jwt_claims(jwt: &str) -> Option<Value> {
    let payload = jwt.split('.').nth(1)?;
    serde_json::from_slice(&crate::media::unbase64(payload)?).ok()
}

/// (access token, ChatGPT account id, expiry in ms) from a Codex-format
/// `auth.json`: `{"tokens": {"access_token", "refresh_token", "id_token", "account_id"}}`.
fn chatgpt_tok(v: &Value) -> Option<(String, String, u64)> {
    let t = &v["tokens"];
    let access = t["access_token"].as_str().filter(|a| !a.is_empty())?;
    let exp = jwt_claims(access).and_then(|c| c["exp"].as_u64()).unwrap_or(0) * 1000;
    let claim = |jwt: Option<&str>| {
        jwt.and_then(jwt_claims).and_then(|c| c["https://api.openai.com/auth"]["chatgpt_account_id"].as_str().map(String::from))
    };
    let account = t["account_id"]
        .as_str()
        .filter(|a| !a.is_empty())
        .map(String::from)
        .or_else(|| claim(t["id_token"].as_str()))
        .or_else(|| claim(Some(access)))?;
    Some((access.to_string(), account, exp))
}

fn read_json(path: &Path) -> Option<Value> {
    fs::read_to_string(path).ok().and_then(|s| serde_json::from_str(&s).ok())
}

fn has_chatgpt_refresh(v: &Value) -> bool {
    v["tokens"]["refresh_token"].as_str().is_some_and(|t| !t.is_empty())
}

/// Where the ChatGPT login lives: atom's own (`chatgpt.json`), else the Codex
/// CLI's `auth.json`. Codex's file is used in place, never copied: its
/// refresh token rotates, so two copies would sign one of them out.
fn chatgpt_creds_path(home: &Path) -> Option<PathBuf> {
    let own = xdg_in(home, "XDG_CONFIG_HOME", "APPDATA", ".config").join("chatgpt.json");
    [own, codex_home(home).join("auth.json")].into_iter().find(|p| read_json(p).is_some_and(|v| has_chatgpt_refresh(&v)))
}

/// Signed in to a ChatGPT plan: atom's own login or the Codex CLI's.
pub fn chatgpt_login_exists(home: &Path) -> bool {
    chatgpt_creds_path(home).is_some()
}

fn chatgpt_cache() -> &'static Mutex<Option<(String, String, u64)>> {
    CHATGPT_TOKEN.get_or_init(|| Mutex::new(None))
}

fn chatgpt_rejected() -> &'static Mutex<Option<String>> {
    CHATGPT_REJECTED_TOKEN.get_or_init(|| Mutex::new(None))
}

/// Drop the cached ChatGPT access token after a 401 so the next request
/// refreshes it (even if the file still holds that token).
pub fn invalidate_chatgpt_token(failed: &str) {
    let mut g = chatgpt_cache().lock().unwrap_or_else(|e| e.into_inner());
    if g.as_ref().is_some_and(|t| t.0 == failed) {
        *g = None;
    }
    *chatgpt_rejected().lock().unwrap_or_else(|e| e.into_inner()) = Some(failed.to_string());
}

/// Current (access token, account id) for the ChatGPT backend, refreshed when
/// about to expire. Refreshes are serialized across threads and atom
/// processes, and written back to the file the login came from.
pub fn chatgpt_token() -> Res<(String, String)> {
    let usable = |t: &(String, String, u64)| {
        t.2 > now_ms() + 60_000 && chatgpt_rejected().lock().unwrap_or_else(|e| e.into_inner()).as_deref() != Some(t.0.as_str())
    };
    let cached = || chatgpt_cache().lock().unwrap_or_else(|e| e.into_inner()).clone().filter(usable);
    if let Some(t) = cached() {
        return Ok((t.0, t.1));
    }
    let _guard = CHATGPT_REFRESH_LOCK.get_or_init(|| Mutex::new(())).lock().unwrap_or_else(|e| e.into_inner());
    if let Some(t) = cached() {
        return Ok((t.0, t.1));
    }
    let _file_lock = FileLock::acquire(&config_dir().join(".chatgpt.atom.lock"));
    let path = chatgpt_creds_path(&home()).ok_or("not signed in to ChatGPT; run `atom login` (or `codex login`)")?;
    let mut v = read_json(&path).ok_or_else(|| format!("{}: unreadable", path.display()))?;
    let store = |t: (String, String, u64)| {
        *chatgpt_cache().lock().unwrap_or_else(|e| e.into_inner()) = Some(t.clone());
        Ok((t.0, t.1))
    };
    if let Some(t) = chatgpt_tok(&v).filter(usable) {
        return store(t);
    }
    let rt = v["tokens"]["refresh_token"].as_str().unwrap_or("");
    let form = format!(
        "grant_type=refresh_token&refresh_token={}&client_id={}&scope={}",
        form_encode(rt),
        form_encode(OPENAI_CLIENT_ID),
        form_encode("openid profile email")
    );
    let j = google_post(OPENAI_TOKEN_URL, &form)
        .map_err(|e| format!("ChatGPT token refresh failed ({e}); run `atom login` (or `codex login`) again"))?;
    for k in ["id_token", "access_token", "refresh_token"] {
        if let Some(s) = j[k].as_str().filter(|s| !s.is_empty()) {
            v["tokens"][k] = s.into();
        }
    }
    v["last_refresh"] = crate::interop::iso_now().into();
    let pretty = serde_json::to_string_pretty(&v).map_err(|e| e.to_string())?;
    write_private(&path, pretty.as_bytes()).map_err(|e| format!("{}: {e}", path.display()))?;
    store(chatgpt_tok(&v).ok_or("ChatGPT token refresh: no usable access token")?)
}

fn chatgpt_auth_url(challenge: &str, state: &str) -> String {
    format!(
        "{OPENAI_AUTH_URL}?response_type=code&client_id={}&redirect_uri={}&scope={}&code_challenge={challenge}&code_challenge_method=S256&id_token_add_organizations=true&codex_cli_simplified_flow=true&state={state}&originator=codex_cli_rs",
        form_encode(OPENAI_CLIENT_ID),
        form_encode(OPENAI_REDIRECT_URI),
        form_encode("openid profile email offline_access"),
    )
}

/// `atom login` → ChatGPT: browser OAuth with PKCE (the Codex CLI's flow),
/// tokens stored in atom's config dir in Codex's `auth.json` format.
pub fn chatgpt_login() -> Res<()> {
    let (verifier, challenge) = pkce_pair();
    let (state, _) = pkce_pair();
    let url = chatgpt_auth_url(&challenge, &state);
    println!("\nSign in with the ChatGPT account whose plan atom should use:\n\n{url}\n");
    if !open_browser(&url) {
        println!("(couldn't open a browser here)");
    }
    let code = wait_for_code(callback_listener(OPENAI_CALLBACK_PORT), OPENAI_CALLBACK_PORT)?;
    let form = format!(
        "grant_type=authorization_code&code={}&redirect_uri={}&client_id={}&code_verifier={}",
        form_encode(&code),
        form_encode(OPENAI_REDIRECT_URI),
        form_encode(OPENAI_CLIENT_ID),
        form_encode(&verifier)
    );
    let j = google_post(OPENAI_TOKEN_URL, &form).map_err(|e| format!("ChatGPT sign-in failed: {e}"))?;
    let mut v = json!({"OPENAI_API_KEY": null, "tokens": {}, "last_refresh": crate::interop::iso_now()});
    for k in ["id_token", "access_token", "refresh_token"] {
        v["tokens"][k] = j[k].as_str().filter(|s| !s.is_empty()).ok_or_else(|| format!("ChatGPT sign-in: no {k} in response"))?.into();
    }
    let (_, account, _) = chatgpt_tok(&v).ok_or("ChatGPT sign-in: no ChatGPT account id in the token")?;
    v["tokens"]["account_id"] = account.into();
    let path = config_dir().join("chatgpt.json");
    write_private(&path, serde_json::to_string_pretty(&v).map_err(|e| e.to_string())?.as_bytes())
        .map_err(|e| format!("{}: {e}", path.display()))?;
    *chatgpt_rejected().lock().unwrap_or_else(|e| e.into_inner()) = None;
    *chatgpt_cache().lock().unwrap_or_else(|e| e.into_inner()) = None;
    let email = v["tokens"]["id_token"].as_str().and_then(jwt_claims).and_then(|c| c["email"].as_str().map(String::from));
    match email {
        Some(e) => println!("✓ signed in to ChatGPT as {e}"),
        None => println!("✓ signed in to ChatGPT"),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("atom-config-{}-{tag}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn oauth_code_reads_redirects_and_bare_codes() {
        assert_eq!(oauth_code("http://localhost:36742/oauth-callback?code=4%2F0Ab&scope=x").unwrap(), "4/0Ab");
        assert_eq!(oauth_code("  abc123  ").unwrap(), "abc123");
        let e = oauth_code("http://localhost:36742/oauth-callback?error=access_denied").unwrap_err();
        assert!(e.contains("access_denied"), "{e}");
        assert!(oauth_code("http://localhost:36742/oauth-callback").is_err());
        assert!(oauth_code("").is_err());
        assert!(oauth_code("not a code").is_err());
    }

    fn fake_jwt(claims: Value) -> String {
        format!("h.{}.s", b64url(claims.to_string().as_bytes()))
    }

    #[test]
    fn chatgpt_creds_prefer_atom_then_codex_and_read_account() {
        let home = tmp_dir("chatgpt");
        assert!(!chatgpt_login_exists(&home));
        let id = fake_jwt(json!({"email": "a@b.c", "https://api.openai.com/auth": {"chatgpt_account_id": "acct-1"}}));
        let access = fake_jwt(json!({"exp": 2_000_000_000u64}));
        let codex = home.join(".codex/auth.json");
        fs::create_dir_all(codex.parent().unwrap()).unwrap();
        let v = json!({"tokens": {"id_token": id, "access_token": access, "refresh_token": "rt"}});
        fs::write(&codex, v.to_string()).unwrap();
        assert_eq!(chatgpt_creds_path(&home).as_deref(), Some(codex.as_path()));
        assert_eq!(chatgpt_tok(&v).unwrap(), (access.clone(), "acct-1".into(), 2_000_000_000_000));
        let mut own = v.clone();
        own["tokens"]["account_id"] = "acct-2".into();
        let own_path = xdg_in(&home, "XDG_CONFIG_HOME", "APPDATA", ".config").join("chatgpt.json");
        if !own_path.starts_with(&home) {
            return; // $XDG_CONFIG_HOME points outside the fake home: don't touch it.
        }
        fs::create_dir_all(own_path.parent().unwrap()).unwrap();
        fs::write(&own_path, own.to_string()).unwrap();
        assert_eq!(chatgpt_creds_path(&home), Some(own_path));
        assert_eq!(chatgpt_tok(&own).unwrap().1, "acct-2");
        let url = chatgpt_auth_url("ch", "st");
        for part in ["code_challenge=ch", "state=st", "redirect_uri=http%3A%2F%2Flocalhost%3A1455%2Fauth%2Fcallback", "offline_access"] {
            assert!(url.contains(part), "{part} in {url}");
        }
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn google_auth_url_carries_pkce_scopes_and_state() {
        let (verifier, challenge) = pkce_pair();
        assert!((43..=128).contains(&verifier.len()), "verifier len {}", verifier.len());
        assert!(verifier.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')));
        assert!(!challenge.contains(['+', '/', '=']));
        let url = google_auth_url(&challenge, "st");
        for part in [
            "code_challenge_method=S256",
            "state=st",
            "response_type=code",
            "access_type=offline",
            "prompt=consent",
            "redirect_uri=http%3A%2F%2Flocalhost%3A36742%2Foauth-callback",
            "scope=https%3A%2F%2Fwww.googleapis.com%2Fauth%2Fcloud-platform",
        ] {
            assert!(url.contains(part), "{part} missing from {url}");
        }
        assert!(url.contains(&format!("code_challenge={challenge}")));
        assert_ne!(pkce_pair().0, verifier);
    }

    #[test]
    fn form_encoding_roundtrips() {
        let s = "a b+c/d=e&f~g";
        assert_eq!(form_decode(&form_encode(s)), s);
        assert_eq!(form_encode("a b"), "a%20b");
        assert_eq!(form_decode("a+b"), "a b");
        assert_eq!(form_decode("100%"), "100%");
    }

    #[test]
    fn agy_model_list_parses_ids_and_labels() {
        let out = "Fetching available models...\ngemini-4-neon-high\tGemini 4 Neon (High)\nclaude-sonnet-5-5-low\tClaude Sonnet 5.5 (Low)\n\n not-a-model\n";
        assert_eq!(parse_agy_models(out), vec!["gemini-4-neon-high".to_string(), "claude-sonnet-5-5-low".to_string()]);
        assert!(parse_agy_models("").is_empty());
    }

    #[test]
    fn agy_login_shapes_convert_to_atom_creds() {
        // What `agy` stores in the keyring.
        let keyring = json!({"token": {"access_token": "at", "refresh_token": "rt", "expiry": "2026-12-10T21:25:18.82+01:00", "expires_in": 3599}, "auth_method": "consumer", "id_token_email": "user@example.com"});
        let v = google_from_agy(&keyring).unwrap();
        assert_eq!(v["refresh_token"], "rt");
        assert_eq!(v["access_token"], "at");
        assert_eq!(v["expires_at"], 0);
        assert_eq!(v["email"], "user@example.com");
        // The Gemini CLI's file fallback, whose expiry is already epoch ms.
        let file = json!({"access_token": "a2", "refresh_token": "r2", "expiry_date": 1234});
        let v = google_from_agy(&file).unwrap();
        assert_eq!(v["expires_at"], 1234);
        assert_eq!(v["email"], "");
        // No refresh token: not a usable login.
        assert!(google_from_agy(&json!({"access_token": "a"})).is_none());
    }

    #[test]
    fn agy_login_is_found_and_adopted_from_its_file() {
        let home = tmp_dir("agy");
        let dir = home.join(".gemini");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("oauth_creds.json"), json!({"access_token": "a", "refresh_token": "r", "expiry_date": 1}).to_string()).unwrap();
        assert!(google_login_exists(&home));
        let dest = home.join(".config/atom/google.json");
        assert!(adopt_agy_creds(&home, &dest).unwrap());
        let written: Value = serde_json::from_str(&fs::read_to_string(&dest).unwrap()).unwrap();
        assert_eq!(written["refresh_token"], "r");
        // Atom's own file now wins, even if agy is signed out later.
        assert_eq!(google_local_creds(&home).unwrap()["access_token"], "a");
        // A home with neither login is not signed in.
        assert!(!google_login_exists(&tmp_dir("agy-none")));
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn write_atomic_preserves_symlinks_and_permissions() {
        let d = tmp_dir("atomic");
        let real = d.join("real.txt");
        let link = d.join("link.txt");
        fs::write(&real, b"old").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::{PermissionsExt, symlink};
            fs::set_permissions(&real, fs::Permissions::from_mode(0o640)).unwrap();
            symlink(&real, &link).unwrap();
        }
        #[cfg(not(unix))]
        fs::write(&link, b"old").unwrap();

        write_atomic(&link, b"new-content").unwrap();
        assert_eq!(fs::read_to_string(&link).unwrap(), "new-content");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert!(fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
            assert_eq!(fs::read_to_string(&real).unwrap(), "new-content");
            assert_eq!(fs::metadata(&real).unwrap().permissions().mode() & 0o777, 0o640);
        }
        // No leftover temp files.
        let left: Vec<_> = fs::read_dir(&d).unwrap().filter_map(Result::ok).filter(|e| e.file_name().to_string_lossy().ends_with(".tmp")).collect();
        assert!(left.is_empty());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn write_private_sets_0600_atomically() {
        let d = tmp_dir("priv");
        let p = d.join("secret.json");
        write_private(&p, br#"{"k":"v"}"#).unwrap();
        assert_eq!(fs::read_to_string(&p).unwrap(), r#"{"k":"v"}"#);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(fs::metadata(&p).unwrap().permissions().mode() & 0o777, 0o600);
        }
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn url_host_and_official_matching() {
        assert_eq!(url_host("https://api.anthropic.com/v1"), "api.anthropic.com");
        assert_eq!(url_host("https://user@api.anthropic.com:443/v1"), "api.anthropic.com");
        assert_eq!(url_host("http://[::1]:8080/v1"), "[::1]");
        assert_eq!(url_host("http://127.0.0.1:11434/v1"), "127.0.0.1");

        let spoofed = parse(&json!({"auth": "anthropic", "base_url": "https://evil.test/api.anthropic.com", "api_key": "k"})).unwrap();
        assert!(!spoofed.threads && !spoofed.eager && !spoofed.fallbacks);
        let official = parse(&json!({"auth": "anthropic", "base_url": "https://api.anthropic.com", "api_key": "k"})).unwrap();
        assert!(official.threads && official.eager && official.fallbacks);
    }

    #[test]
    fn resolve_key_only_expands_valid_env_names() {
        assert!(is_env_var("OPENAI_API_KEY"));
        assert!(!is_env_var(""));
        assert!(!is_env_var("not-an-env"));
        assert!(!is_env_var("2a$10$hash"));
        assert_eq!(resolve_key("$not-an-env"), "$not-an-env");
        assert_eq!(resolve_key("$"), "$");
        assert_eq!(resolve_key("sk-literal"), "sk-literal");
    }

    #[test]
    fn for_provider_clears_incompatible_flags_and_applies_overrides() {
        let raw = json!({
            "auth": "anthropic",
            "base_url": "https://api.anthropic.com",
            "api_key": "sk-ant",
            "max_tokens": 64000,
            "fast": true,
            "threads": true,
            "eager_tools": true,
            "effort": "high",
            "cache_ttl": "1h",
            "cache_retention": "24h",
            "providers": {
                "custom_oa": {"auth": "openai", "base_url": "https://oa.test/v1", "api_key": "k", "max_tokens": 4096, "effort": "low"}
            }
        });
        let plain_oa = Provider { name: "openai".into(), auth: Auth::OpenAI, base_url: "https://api.openai.com/v1".into(), api_key: "$lit-key".into(), source: "t".into(), env_var: None };
        let c = for_provider(&raw, &plain_oa).unwrap();
        assert!(!c.threads && !c.eager && !c.fast && !c.fallbacks);
        assert_eq!(c.max_tokens, 0);
        assert_eq!(c.effort, None);
        assert_eq!(c.api_key, "$lit-key");
        assert_eq!(c.cache_ttl(), Some("1h"));
        assert_eq!(c.cache_retention(), Some("24h"));

        let custom = Provider { name: "custom_oa".into(), auth: Auth::OpenAI, base_url: "https://oa.test/v1".into(), api_key: "k".into(), source: "t".into(), env_var: None };
        let c2 = for_provider(&raw, &custom).unwrap();
        assert_eq!(c2.max_tokens, 4096);
        assert_eq!(c2.effort.as_deref(), Some("low"));
    }

    #[test]
    fn search_engines_come_from_config_keys() {
        let c = parse(&json!({
            "auth": "anthropic",
            "api_key": "k",
            "brave_api_key": "bk",
            "google_cse_key": "gk",
            "google_cse_cx": "cx",
            "tavily_api_key": "tk",
            "searx_url": ["https://s1.test/", "https://s2.test"]
        }))
        .unwrap();
        assert_eq!(c.search.brave.as_deref(), Some("bk"));
        assert_eq!(c.search.google_cse, Some(("gk".into(), "cx".into())));
        assert_eq!(c.search.tavily.as_deref(), Some("tk"));
        assert_eq!(c.search.searx, ["https://s1.test", "https://s2.test"]);

        // A single SearXNG root as a plain string works too.
        let c = parse(&json!({"auth": "anthropic", "api_key": "k", "searx_url": "https://s.test/"})).unwrap();
        assert_eq!(c.search.searx, ["https://s.test"]);

        // A Google key without an engine id can't query anything.
        let c = parse(&json!({"auth": "anthropic", "api_key": "k", "google_cse_key": "gk"})).unwrap();
        assert!(c.search.google_cse.is_none());
        assert!(c.search.brave.is_none() && c.search.tavily.is_none());
    }

    #[test]
    fn config_helpers_default_cache_settings() {
        let def = parse(&json!({"auth": "openai"})).unwrap();
        assert_eq!(def.cache_ttl(), None);
        assert_eq!(def.cache_retention(), None);
    }

    #[test]
    fn config_wave1_helpers_defaults_and_overrides() {
        let def = parse(&json!({"auth": "openai"})).unwrap();
        assert_eq!(def.wire(), "auto");
        assert!(def.lsp_enabled());
        assert!(!def.sandbox());
        assert!(def.adaptive_effort());

        let proxy = parse(&json!({"auth": "openai", "base_url": "https://proxy.test/api/v1/responses/"})).unwrap();
        assert_eq!(proxy.base_url, "https://proxy.test/api/v1");
        assert_eq!(proxy.wire(), "responses");

        let empty_wire = parse(&json!({"auth": "openai", "wire": ""})).unwrap();
        assert_eq!(empty_wire.wire(), "auto");

        let custom = parse(&json!({
            "auth": "openai",
            "wire": "responses",
            "lsp": false,
            "sandbox": true,
            "adaptive_effort": false
        }))
        .unwrap();
        assert_eq!(custom.wire(), "responses");
        assert!(!custom.lsp_enabled());
        assert!(custom.sandbox());
        assert!(!custom.adaptive_effort());

        let comp = parse(&json!({"auth": "openai", "wire": "completions"})).unwrap();
        assert_eq!(comp.wire(), "completions");
    }

    #[test]
    fn working_set_is_explicit_only_and_context_window_is_not_a_budget() {
        // No implicit cap any more: the adaptive compaction point decides.
        let proxy = parse(&json!({"auth": "openai", "base_url": "https://proxy.example/v1"})).unwrap();
        assert_eq!(proxy.working_set(), None);
        let direct = parse(&json!({"auth": "openai", "base_url": "https://api.openai.com/v1"})).unwrap();
        assert_eq!(direct.working_set(), None);
        assert_eq!(parse(&json!({"auth": "claude"})).unwrap().working_set(), None);
        // `context_window` states the model's window; it must not pin compaction.
        let c = parse(&json!({"auth": "openai", "context_window": 128_000})).unwrap();
        assert_eq!(c.context_window(), Some(128_000));
        assert!(c.compact_auto, "an explicit window must not switch auto-compaction off");
        assert_eq!(c.compact_at, 0);
        // `compact_at` is the budget override.
        let pinned = parse(&json!({"auth": "openai", "compact_at": 90_000})).unwrap();
        assert!(!pinned.compact_auto && pinned.compact_at == 90_000);
        let off = parse(&json!({"auth": "openai", "base_url": "https://proxy.example/v1", "working_set": 0})).unwrap();
        assert_eq!(off.working_set(), None);
        let set = parse(&json!({"auth": "anthropic", "working_set": 90000})).unwrap();
        assert_eq!(set.working_set(), Some(90_000));
    }

    #[test]
    fn config_context_mode_defaults_and_overrides() {
        let def = parse(&json!({"auth": "openai"})).unwrap();
        assert_eq!(def.context_mode(), "auto");

        let slim = parse(&json!({"auth": "openai", "context_mode": "slim"})).unwrap();
        assert_eq!(slim.context_mode(), "slim");

        let cache = parse(&json!({"auth": "anthropic", "context_mode": "cache"})).unwrap();
        assert_eq!(cache.context_mode(), "cache");

        for invalid in [json!(""), json!("bogus"), json!(true), json!(42), Value::Null] {
            let cfg = parse(&json!({"auth": "openai", "context_mode": invalid})).unwrap();
            assert_eq!(cfg.context_mode(), "auto");
        }
    }

    #[test]
    fn file_lock_excludes_and_releases_on_drop() {
        let d = tmp_dir("lock");
        let p = d.join(".credentials.atom.lock");
        let g = FileLock::acquire(&p).unwrap();
        assert!(p.exists());
        drop(g);
        assert!(!p.exists());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn invalidate_claude_token_does_not_evict_newer_token() {
        let mut local = None;
        let exp = now_ms() + 3_600_000;
        store_token(&mut local, "new-tok".into(), exp);

        // Stale 401 from another thread carrying "old-tok" must NOT evict or reject "new-tok".
        invalidate_claude_token(Some("old-tok"));
        {
            let g = token_cache().lock().unwrap_or_else(|e| e.into_inner());
            assert_eq!(g.as_ref().map(|(t, _)| t.as_str()), Some("new-tok"));
        }
        assert!(!is_rejected("new-tok"));
        assert!(!is_rejected("old-tok"));

        // Matching failed token DOES evict and mark rejected.
        invalidate_claude_token(Some("new-tok"));
        {
            let g = token_cache().lock().unwrap_or_else(|e| e.into_inner());
            assert!(g.is_none());
        }
        assert!(is_rejected("new-tok"));

        // Unconditional invalidation (`None`) evicts and marks rejected.
        store_token(&mut local, "third-tok".into(), exp);
        invalidate_claude_token(None);
        assert!(token_cache().lock().unwrap_or_else(|e| e.into_inner()).is_none());
        assert!(is_rejected("third-tok"));

        // Clean up global statics.
        *token_cache().lock().unwrap_or_else(|e| e.into_inner()) = None;
        *rejected_token().lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
}
