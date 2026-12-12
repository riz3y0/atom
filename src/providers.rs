//! Every provider usable on this machine: Claude Code login, API keys in the
//! environment, OpenCode and Codex credentials, and local model servers.

use crate::config::{Auth, Config, is_env_var, url_host};
use serde_json::Value;
use std::collections::HashSet;
use std::fs;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::Duration;

#[derive(Clone)]
pub struct Provider {
    pub name: String,
    pub auth: Auth,
    pub base_url: String,
    pub api_key: String,
    /// Where it was found, for display; never the key.
    pub source: String,
    /// Environment variable the key came from, so login can save "$VAR".
    pub env_var: Option<String>,
}

/// Known endpoints by provider name.
pub const ENDPOINTS: [(&str, Auth, &str); 16] = [
    ("anthropic", Auth::Anthropic, "https://api.anthropic.com"),
    ("openai", Auth::OpenAI, "https://api.openai.com/v1"),
    ("openrouter", Auth::OpenAI, "https://openrouter.ai/api/v1"),
    ("groq", Auth::OpenAI, "https://api.groq.com/openai/v1"),
    ("deepseek", Auth::OpenAI, "https://api.deepseek.com/v1"),
    ("mistral", Auth::OpenAI, "https://api.mistral.ai/v1"),
    ("gemini", Auth::OpenAI, "https://generativelanguage.googleapis.com/v1beta/openai"),
    ("xai", Auth::OpenAI, "https://api.x.ai/v1"),
    ("together", Auth::OpenAI, "https://api.together.xyz/v1"),
    ("fireworks", Auth::OpenAI, "https://api.fireworks.ai/inference/v1"),
    ("cerebras", Auth::OpenAI, "https://api.cerebras.ai/v1"),
    ("moonshot", Auth::OpenAI, "https://api.moonshot.ai/v1"),
    ("zai", Auth::OpenAI, "https://api.z.ai/api/paas/v4"),
    ("dashscope", Auth::OpenAI, "https://dashscope-intl.aliyuncs.com/compatible-mode/v1"),
    ("nvidia", Auth::OpenAI, "https://integrate.api.nvidia.com/v1"),
    ("huggingface", Auth::OpenAI, "https://router.huggingface.co/v1"),
];
/// Environment variables holding an API key, and the provider they belong to.
const ENV_KEYS: [(&str, &str); 17] = [
    ("ANTHROPIC_API_KEY", "anthropic"),
    ("OPENAI_API_KEY", "openai"),
    ("OPENROUTER_API_KEY", "openrouter"),
    ("GROQ_API_KEY", "groq"),
    ("DEEPSEEK_API_KEY", "deepseek"),
    ("MISTRAL_API_KEY", "mistral"),
    ("GEMINI_API_KEY", "gemini"),
    ("GOOGLE_API_KEY", "gemini"),
    ("XAI_API_KEY", "xai"),
    ("TOGETHER_API_KEY", "together"),
    ("FIREWORKS_API_KEY", "fireworks"),
    ("CEREBRAS_API_KEY", "cerebras"),
    ("MOONSHOT_API_KEY", "moonshot"),
    ("ZAI_API_KEY", "zai"),
    ("DASHSCOPE_API_KEY", "dashscope"),
    ("NVIDIA_API_KEY", "nvidia"),
    ("HF_TOKEN", "huggingface"),
];
/// Local OpenAI-compatible servers: (name, label, port).
pub const LOCAL: [(&str, &str, u16); 4] =
    [("ollama", "Ollama", 11434), ("lmstudio", "LM Studio", 1234), ("llamacpp", "llama.cpp server", 8080), ("vllm", "vLLM", 8000)];

/// The provider atom's own config points at, always named "default".
pub fn from_config(cfg: &Config) -> Provider {
    Provider {
        name: "default".into(),
        auth: cfg.auth,
        base_url: cfg.base_url.clone(),
        api_key: cfg.api_key.clone(),
        source: "config.json".into(),
        env_var: None,
    }
}

fn norm_url(u: &str) -> String {
    u.trim_end_matches('/').to_ascii_lowercase()
}

fn merge_providers(cfg: &Config, configured_extra: Vec<Provider>, discovered: Vec<Provider>) -> Vec<Provider> {
    let mut v = vec![from_config(cfg)];
    v.extend(configured_extra);
    let def_auth = v[0].auth;
    let def_base = norm_url(&v[0].base_url);
    for p in discovered {
        if v.iter().any(|x| x.name == p.name) {
            continue;
        }
        if p.auth == def_auth && norm_url(&p.base_url) == def_base {
            continue;
        }
        v.push(p);
    }
    v
}

/// Atom's config first (its default, then its `providers`), then everything
/// `discover` finds; one per name, skipping discovered duplicates of `default`.
pub fn all(cfg: &Config) -> Vec<Provider> {
    let env = |k: &str| std::env::var(k).ok();
    merge_providers(cfg, configured(&cfg.raw, &env), discover(&crate::config::home(), &env))
}

/// The extra providers in config.json: "providers": {"name": {"auth",
/// "base_url", "api_key"}}, keys as "$ENV_VAR" or literal.
pub fn configured(raw: &Value, env: &dyn Fn(&str) -> Option<String>) -> Vec<Provider> {
    let mut v = vec![];
    for (name, p) in raw["providers"].as_object().into_iter().flatten() {
        let auth = match p["auth"].as_str().unwrap_or("openai") {
            "claude" => Auth::Claude,
            "anthropic" => Auth::Anthropic,
            "google" => Auth::Google,
            "chatgpt" => Auth::ChatGpt,
            _ => Auth::OpenAI,
        };
        let key = p["api_key"].as_str().unwrap_or("");
        let (api_key, env_var) = match key.strip_prefix('$').filter(|var| is_env_var(var)) {
            Some(var) => (env(var).unwrap_or_default(), Some(var.to_string())),
            None => (key.to_string(), None),
        };
        let base_url = match (auth, p["base_url"].as_str().filter(|b| !b.is_empty())) {
            (Auth::Claude, _) => "https://api.anthropic.com".to_string(),
            (Auth::Anthropic, None) => "https://api.anthropic.com".to_string(),
            (Auth::Google, None) => crate::config::ANTIGRAVITY_ENDPOINTS[0].to_string(),
            (Auth::ChatGpt, None) => crate::config::CHATGPT_BASE.to_string(),
            (_, Some(b)) => b.trim_end_matches('/').to_string(),
            (Auth::OpenAI, None) => match ENDPOINTS.iter().find(|e| e.0 == name.as_str() && e.1 == Auth::OpenAI) {
                Some(&(_, _, b)) => b.to_string(),
                None => continue,
            },
        };
        v.push(Provider { name: name.clone(), auth, base_url, api_key, source: "config.json".into(), env_var });
    }
    v
}

/// Providers found on this machine, deduplicated by name (first wins).
pub fn discover(home: &Path, env: &dyn Fn(&str) -> Option<String>) -> Vec<Provider> {
    gather(home, env, true)
}

fn gather(home: &Path, env: &dyn Fn(&str) -> Option<String>, probe: bool) -> Vec<Provider> {
    let mut v = vec![];
    if crate::config::claude_login_exists(home) {
        v.push(Provider {
            name: "claude".into(),
            auth: Auth::Claude,
            base_url: "https://api.anthropic.com".into(),
            api_key: String::new(),
            source: "Claude Code login".into(),
            env_var: None,
        });
    }
    if crate::config::google_login_exists(home) {
        v.push(Provider {
            name: "google".into(),
            auth: Auth::Google,
            base_url: crate::config::ANTIGRAVITY_ENDPOINTS[0].into(),
            api_key: String::new(),
            source: "Google Antigravity login".into(),
            env_var: None,
        });
    }
    if crate::config::chatgpt_login_exists(home) {
        v.push(Provider {
            name: "chatgpt".into(),
            auth: Auth::ChatGpt,
            base_url: crate::config::CHATGPT_BASE.into(),
            api_key: String::new(),
            source: "ChatGPT login".into(),
            env_var: None,
        });
    }
    for (var, name) in ENV_KEYS {
        if let Some(key) = env(var).filter(|k| !k.is_empty()) {
            if let Some(p) = endpoint(name, key, format!("env {var}"), Some(var.into())) {
                v.push(p);
            }
        }
    }
    v.extend(opencode(home, env));
    let codex = env("CODEX_HOME").filter(|p| !p.is_empty()).map_or(home.join(".codex"), PathBuf::from);
    let codex_key = read_json(&codex.join("auth.json")).and_then(|a| a["OPENAI_API_KEY"].as_str().filter(|k| !k.is_empty()).map(String::from));
    v.extend(codex_key.and_then(|k| endpoint("openai", k, "codex".into(), None)));
    if probe {
        let hs: Vec<_> = LOCAL
            .iter()
            .map(|&(name, label, port)| {
                let base = format!("http://localhost:{port}/v1");
                thread::spawn(move || {
                    answers(&base).then(|| Provider {
                        name: name.into(),
                        auth: Auth::OpenAI,
                        base_url: base,
                        api_key: String::new(),
                        source: format!("{label} (local)"),
                        env_var: None,
                    })
                })
            })
            .collect();
        v.extend(hs.into_iter().filter_map(|h| h.join().ok().flatten()));
    }
    let mut seen = HashSet::new();
    v.retain(|p| seen.insert(p.name.clone()));
    v
}

/// A known endpoint with this key; None for an unknown name.
fn endpoint(name: &str, api_key: String, source: String, env_var: Option<String>) -> Option<Provider> {
    let &(_, auth, base) = ENDPOINTS.iter().find(|e| e.0 == name)?;
    Some(Provider { name: name.into(), auth, base_url: base.into(), api_key, source, env_var })
}

/// OpenCode (and InfiniteOC): providers in opencode.json(c) and keys in auth.json.
fn opencode(home: &Path, env: &dyn Fn(&str) -> Option<String>) -> Vec<Provider> {
    let dir = |var: &str, fallback: &str| {
        env(var).filter(|p| p.starts_with('/')).map_or(home.join(fallback), PathBuf::from).join("opencode")
    };
    let conf_dir = dir("XDG_CONFIG_HOME", ".config");
    let data_dir = dir("XDG_DATA_HOME", ".local/share");
    let conf = ["opencode.json", "opencode.jsonc"].iter().find_map(|f| read_json(&conf_dir.join(f)));
    let auth = read_json(&data_dir.join("auth.json")).unwrap_or(Value::Null);
    let mut out = vec![];
    for (id, p) in conf.as_ref().and_then(|c| c["provider"].as_object()).into_iter().flatten() {
        let opts = &p["options"];
        let raw = opts["apiKey"].as_str();
        let (mut key, mut env_var) = match raw {
            Some(r) => key_ref(r, home, &conf_dir, env),
            None => (String::new(), None),
        };
        let stored = &auth[id.as_str()];
        if key.is_empty() && stored["type"] == "api" {
            key = stored["key"].as_str().unwrap_or_default().into();
            env_var = None;
        }
        // A key that was declared but didn't resolve leaves the provider unusable.
        if key.is_empty() && raw.is_some() {
            continue;
        }
        let base = opts["baseURL"].as_str().map(|b| b.trim_end_matches('/').to_string());
        let anthropic_host = base.as_deref().is_some_and(|b| url_host(b).eq_ignore_ascii_case("api.anthropic.com"));
        let anthropic = id.contains("anthropic") || p["npm"].as_str().is_some_and(|n| n.contains("anthropic")) || anthropic_host;
        let known = ENDPOINTS.iter().find(|e| e.0 == id.as_str());
        let (auth_kind, default_base) = match known {
            Some(&(_, _, b)) if anthropic_host => (Auth::Anthropic, b.to_string()),
            Some(&(_, a, b)) => (a, b.to_string()),
            None if anthropic => (Auth::Anthropic, String::new()),
            None => (Auth::OpenAI, String::new()),
        };
        let base = base.unwrap_or(default_base);
        if base.is_empty() {
            continue;
        }
        out.push(Provider { name: id.clone(), auth: auth_kind, base_url: base, api_key: key, source: "opencode".into(), env_var });
    }
    // Stored API keys for known providers that the config doesn't mention.
    for (id, a) in auth.as_object().into_iter().flatten() {
        if a["type"] != "api" {
            continue;
        }
        if let Some(key) = a["key"].as_str().filter(|k| !k.is_empty()) {
            if let Some(p) = endpoint(id, key.into(), "opencode".into(), None) {
                out.push(p);
            }
        }
    }
    out
}

/// An OpenCode `apiKey`: "{env:VAR}", "{file:path}" or a literal.
fn key_ref(raw: &str, home: &Path, conf_dir: &Path, env: &dyn Fn(&str) -> Option<String>) -> (String, Option<String>) {
    if let Some(var) = raw.strip_prefix("{env:").and_then(|r| r.strip_suffix('}')) {
        return (env(var).unwrap_or_default(), Some(var.into()));
    }
    if let Some(file) = raw.strip_prefix("{file:").and_then(|r| r.strip_suffix('}')) {
        let path = match file.strip_prefix("~/") {
            Some(rest) => home.join(rest),
            None if Path::new(file).is_absolute() => PathBuf::from(file),
            None => conf_dir.join(file),
        };
        return (fs::read_to_string(path).map(|s| s.trim().to_string()).unwrap_or_default(), None);
    }
    (raw.to_string(), None)
}

/// Parses JSON with comments and trailing commas (JSONC).
fn read_json(path: &Path) -> Option<Value> {
    serde_json::from_str(&strip_jsonc(&fs::read_to_string(path).ok()?)).ok()
}

fn strip_jsonc(s: &str) -> String {
    // Pass 1: strip // line comments and /* ... */ block comments, preserving strings.
    let mut no_comments = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    let mut in_str = false;
    while let Some(c) = chars.next() {
        if in_str {
            no_comments.push(c);
            match c {
                '\\' => no_comments.extend(chars.next()),
                '"' => in_str = false,
                _ => {}
            }
            continue;
        }
        match c {
            '"' => {
                in_str = true;
                no_comments.push(c);
            }
            '/' if chars.peek() == Some(&'/') => {
                for n in chars.by_ref() {
                    if n == '\n' {
                        no_comments.push('\n');
                        break;
                    }
                }
            }
            '/' if chars.peek() == Some(&'*') => {
                chars.next();
                let mut prev = ' ';
                for n in chars.by_ref() {
                    if prev == '*' && n == '/' {
                        break;
                    }
                    prev = n;
                }
                no_comments.push(' ');
            }
            _ => no_comments.push(c),
        }
    }
    // Pass 2: remove trailing commas before `}` or `]`, preserving strings.
    let mut out = String::with_capacity(no_comments.len());
    let mut chars = no_comments.chars().peekable();
    let mut in_str = false;
    while let Some(c) = chars.next() {
        if in_str {
            out.push(c);
            match c {
                '\\' => out.extend(chars.next()),
                '"' => in_str = false,
                _ => {}
            }
            continue;
        }
        match c {
            '"' => {
                in_str = true;
                out.push(c);
            }
            ',' if matches!(chars.clone().find(|n| !n.is_whitespace()), Some('}' | ']')) => {}
            _ => out.push(c),
        }
    }
    out
}

/// Whether an OpenAI-compatible model server answers GET {base}/models within 300ms.
fn answers(base: &str) -> bool {
    match crate::api::shared_http().get(&format!("{base}/models")).timeout(Duration::from_millis(300)).call() {
        Ok(r) if r.status() == 200 => {
            let mut buf = String::new();
            let _ = r.into_reader().take(2 << 20).read_to_string(&mut buf);
            serde_json::from_str::<Value>(&buf)
                .ok()
                .is_some_and(|v| v.get("data").is_some() || v.get("models").is_some())
        }
        Err(crate::http::Error::Status(401, r)) => {
            let _ = r.into_string();
            true
        }
        Ok(r) | Err(crate::http::Error::Status(_, r)) => {
            let _ = r.into_string();
            false
        }
        Err(_) => false,
    }
}

/// Splits "provider:model" when the part before the first ':' is a known
/// provider name; anything else (including "llama3:8b") is a plain id.
pub fn split<'a, 'b>(id: &'a str, known: &'b [Provider]) -> (Option<&'b Provider>, &'a str) {
    if let Some((name, rest)) = id.split_once(':') {
        if let Some(p) = known.iter().find(|p| p.name == name).filter(|_| !rest.is_empty()) {
            return (Some(p), rest);
        }
    }
    (None, id)
}

/// Name of the provider a model id belongs to; plain ids are "default".
pub fn owner<'a>(id: &'a str, known: &'a [Provider]) -> &'a str {
    split(id, known).0.map_or("default", |p| p.name.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extra_providers_in_config() {
        let raw = serde_json::json!({"providers": {
            "overspend1": {"auth": "openai", "base_url": "https://api.overspend1.xyz/v1/", "api_key": "$OVER_KEY"},
            "claude": {"auth": "claude"},
            "broken": {"auth": "openai"}
        }});
        let env = |k: &str| (k == "OVER_KEY").then(|| "secret".to_string());
        let mut v = configured(&raw, &env);
        v.sort_by(|a, b| a.name.cmp(&b.name));
        let got: Vec<(&str, &str, &str)> = v.iter().map(|p| (p.name.as_str(), p.base_url.as_str(), p.api_key.as_str())).collect();
        assert_eq!(got, [("claude", "https://api.anthropic.com", ""), ("overspend1", "https://api.overspend1.xyz/v1", "secret")]);
        assert_eq!(v[1].env_var.as_deref(), Some("OVER_KEY"));
    }
    use std::io::{Read, Write};
    use std::net::TcpListener;

    fn fake_home(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("atom-providers-{}-{tag}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn put(path: PathBuf, body: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, body).unwrap();
    }

    #[test]
    fn finds_providers_without_leaking_keys() {
        let home = fake_home("main");
        put(home.join(".claude/.credentials.json"), r#"{"claudeAiOauth":{}}"#);
        put(
            home.join(".config/opencode/opencode.json"),
            r#"{
              // a comment, with "quotes" inside
              "provider": {
                "myproxy": { "options": { "baseURL": "http://proxy.test/v1/", "apiKey": "{env:PROXY_KEY}", }, },
                "groq": { "options": { "apiKey": "{env:GROQ_FROM_CONFIG}" } },
                "bare": { "options": { "baseURL": "http://bare.test/v1" } }
              }
            }"#,
        );
        put(
            home.join(".local/share/opencode/auth.json"),
            r#"{"deepseek": {"type": "api", "key": "sk-stored-deepseek"},
                "xai": {"type": "oauth", "access": "tok", "refresh": "r", "expires": 1},
                "unknownco": {"type": "api", "key": "sk-unknown"}}"#,
        );
        put(home.join(".codex/auth.json"), r#"{"OPENAI_API_KEY": "sk-codex-secret"}"#);
        let env = |k: &str| match k {
            "OPENROUTER_API_KEY" => Some("sk-or-secret".to_string()),
            "ANTHROPIC_API_KEY" => Some("sk-ant-secret".to_string()),
            "PROXY_KEY" => Some("sk-proxy-secret".to_string()),
            "GROQ_FROM_CONFIG" => Some("sk-groq-secret".to_string()),
            _ => None,
        };
        let list = gather(&home, &env, false);
        let names: Vec<&str> = list.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, ["claude", "anthropic", "openrouter", "bare", "groq", "myproxy", "deepseek", "openai"]);
        let get = |n: &str| list.iter().find(|p| p.name == n).unwrap();
        assert_eq!(get("openrouter").base_url, "https://openrouter.ai/api/v1");
        assert_eq!(get("anthropic").auth, Auth::Anthropic);
        assert_eq!(get("myproxy").base_url, "http://proxy.test/v1");
        assert_eq!(get("myproxy").api_key, "sk-proxy-secret");
        assert_eq!(get("myproxy").env_var.as_deref(), Some("PROXY_KEY"));
        assert_eq!(get("groq").base_url, "https://api.groq.com/openai/v1");
        assert_eq!(get("deepseek").api_key, "sk-stored-deepseek");
        assert!(get("deepseek").env_var.is_none());
        assert_eq!(get("bare").api_key, "");
        assert!(list.iter().all(|p| !p.source.contains("sk-")));
        assert!(list.iter().all(|p| p.name != "xai" && p.name != "unknownco"));
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn unresolved_env_key_skips_the_provider() {
        let home = fake_home("unresolved");
        put(home.join(".config/opencode/opencode.jsonc"), r#"{"provider":{"groq":{"options":{"apiKey":"{env:NOPE}"}}}}"#);
        let list = gather(&home, &|_| None, false);
        assert!(list.is_empty());
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn splits_provider_prefixes() {
        let known = vec![
            Provider { name: "openrouter".into(), auth: Auth::OpenAI, base_url: String::new(), api_key: String::new(), source: String::new(), env_var: None },
            Provider { name: "ollama".into(), auth: Auth::OpenAI, base_url: String::new(), api_key: String::new(), source: String::new(), env_var: None },
        ];
        let (p, m) = split("openrouter:anthropic/claude-sonnet-4", &known);
        assert_eq!((p.map(|p| p.name.as_str()), m), (Some("openrouter"), "anthropic/claude-sonnet-4"));
        let (p, m) = split("ollama:llama3:8b", &known);
        assert_eq!((p.map(|p| p.name.as_str()), m), (Some("ollama"), "llama3:8b"));
        assert_eq!(split("llama3:8b", &known).1, "llama3:8b");
        assert!(split("llama3:8b", &known).0.is_none());
        assert!(split("sonnet", &known).0.is_none());
        assert!(split("openrouter:", &known).0.is_none());
        assert_eq!(owner("gpt-4o", &known), "default");
        assert_eq!(owner("openrouter:x", &known), "openrouter");
    }

    fn serve_once(resp: &'static [u8]) -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        thread::spawn(move || {
            if let Ok((mut s, _)) = listener.accept() {
                let mut buf = [0u8; 1024];
                let _ = s.read(&mut buf);
                let _ = s.write_all(resp);
            }
        });
        port
    }

    #[test]
    fn local_probe_needs_an_answer_on_models() {
        let p_data = serve_once(b"HTTP/1.1 200 OK\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{\"data\":[]}");
        assert!(answers(&format!("http://127.0.0.1:{p_data}/v1")));
        let p_models = serve_once(b"HTTP/1.1 200 OK\r\nContent-Length: 13\r\nConnection: close\r\n\r\n{\"models\":[]}");
        assert!(answers(&format!("http://127.0.0.1:{p_models}/v1")));
        let p_401 = serve_once(b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        assert!(answers(&format!("http://127.0.0.1:{p_401}/v1")));
        let p_html = serve_once(b"HTTP/1.1 200 OK\r\nContent-Length: 12\r\nConnection: close\r\n\r\n<html></html>");
        assert!(!answers(&format!("http://127.0.0.1:{p_html}/v1")));
        let p_empty_json = serve_once(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}");
        assert!(!answers(&format!("http://127.0.0.1:{p_empty_json}/v1")));
        let p_404 = serve_once(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        assert!(!answers(&format!("http://127.0.0.1:{p_404}/v1")));
        let closed = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        assert!(!answers(&format!("http://127.0.0.1:{closed}/v1")));
    }

    #[test]
    fn strip_jsonc_handles_trailing_comma_before_comments() {
        let raw = r#"{
            "a": 1, // trailing comment before brace
        }"#;
        let v: Value = serde_json::from_str(&strip_jsonc(raw)).unwrap();
        assert_eq!(v["a"], 1);

        let block = r#"{"url": "https://a.test/x, /* not a comment */", "arr": [1, /* c */ ], }"#;
        let v2: Value = serde_json::from_str(&strip_jsonc(block)).unwrap();
        assert_eq!(v2["url"], "https://a.test/x, /* not a comment */");
        assert_eq!(v2["arr"], serde_json::json!([1]));
    }

    #[test]
    fn configured_allows_openai_without_base_url_and_opencode_detects_anthropic_host() {
        let raw = serde_json::json!({"providers": {
            "openai": {"auth": "openai", "api_key": "$OA_KEY"}
        }});
        let v = configured(&raw, &|k| (k == "OA_KEY").then(|| "sk-1".into()));
        assert_eq!(v.len(), 1);
        assert_eq!(v[0].base_url, "https://api.openai.com/v1");
        assert_eq!(v[0].api_key, "sk-1");

        let home = fake_home("oc-ant");
        put(
            home.join(".config/opencode/opencode.json"),
            r#"{"provider": {"custom_claude": {"options": {"baseURL": "https://api.anthropic.com/", "apiKey": "sk-ant"}}}}"#,
        );
        let list = gather(&home, &|_| None, false);
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].auth, Auth::Anthropic);
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn merge_providers_deduplicates_default_endpoint() {
        let cfg = Config {
            raw: Value::Null,
            auth: Auth::Anthropic,
            base_url: "https://api.anthropic.com".into(),
            api_key: "sk-1".into(),
            model: "m".into(),
            max_tokens: 100,
            effort: None,
            compact_at: 1000,
            fallbacks: false,
            threads: false,
            eager: false,
            fast: false,
            keepalive_min: 0,
            show_thinking: true,
            compact_auto: false,
            compact_cap: 1000,
            search: Default::default(),
            subagent_model: None,
        };
        let discovered = vec![
            Provider { name: "anthropic".into(), auth: Auth::Anthropic, base_url: "https://api.anthropic.com/".into(), api_key: "sk-1".into(), source: "env".into(), env_var: None },
            Provider { name: "claude".into(), auth: Auth::Claude, base_url: "https://api.anthropic.com".into(), api_key: String::new(), source: "claude".into(), env_var: None },
            Provider { name: "openai".into(), auth: Auth::OpenAI, base_url: "https://api.openai.com/v1".into(), api_key: "sk-2".into(), source: "env".into(), env_var: None },
        ];
        let out = merge_providers(&cfg, vec![], discovered);
        let names: Vec<&str> = out.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, ["default", "claude", "openai"]);
    }
}
