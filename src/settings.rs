//! The settings `/settings` shows and edits: plain keys of the user's config.json.
//! Command-line flags and environment variables win over what is saved here.

use crate::Res;
use crate::config::{self, config_path, read_config, save_config};
use serde_json::{Value, json};
use std::path::Path;
use std::sync::Mutex;

/// What a setting accepts.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Kind {
    Toggle,
    /// On, off, or decided by the provider (no saved value).
    Auto,
    Choice(&'static [&'static str]),
    /// Smallest and largest value; `zero` allows 0 as well (off or automatic).
    Number { min: u64, max: u64, zero: bool },
    Text,
    /// Text that is never shown or kept in the prompt history.
    Secret,
}

pub struct Setting {
    pub key: &'static str,
    pub about: &'static str,
    pub kind: Kind,
    /// What applies without a saved value, as shown.
    pub default: &'static str,
    /// Read only when atom starts.
    pub restart: bool,
}

const fn live(key: &'static str, kind: Kind, default: &'static str, about: &'static str) -> Setting {
    Setting { key, about, kind, default, restart: false }
}

const fn restart(key: &'static str, kind: Kind, default: &'static str, about: &'static str) -> Setting {
    Setting { key, about, kind, default, restart: true }
}

const fn number(min: u64, max: u64) -> Kind {
    Kind::Number { min, max, zero: false }
}

const fn or_zero(min: u64, max: u64) -> Kind {
    Kind::Number { min, max, zero: true }
}

pub const SETTINGS: &[Setting] = &[
    live("model", Kind::Text, "provider's default", "model of the default provider for new sessions"),
    live("subagent_model", Kind::Text, "main model", "model for subagents"),
    live("effort", Kind::Choice(&["default", "low", "medium", "high", "xhigh", "max"]), "default", "reasoning effort"),
    live("adaptive_effort", Kind::Toggle, "on", "raise the effort while the model is stuck"),
    live("fast", Kind::Toggle, "off", "fast output mode (supported models, premium price)"),
    live("show_thinking", Kind::Toggle, "on", "ask the model for readable thinking summaries"),
    live("max_tokens", number(1, 1_000_000), "provider's default", "longest reply, in tokens"),
    restart("model_tier", Kind::Choice(&["default", "tiny", "small", "full"]), "default", "prompt size, instead of guessing it from the model"),
    restart("auto_accept", Kind::Toggle, "off", "start with auto-accept on: no approval prompts (like --yolo)"),
    live("sandbox", Kind::Toggle, "off", "run commands inside the OS sandbox"),
    live("lsp", Kind::Toggle, "on", "language servers and diagnostics"),
    restart("code_mode", Kind::Toggle, "off", "tools only through python (needs python3)"),
    restart("mods", Kind::Toggle, "on", "load installed mods"),
    live("context_mode", Kind::Choice(&["auto", "slim", "cache"]), "auto", "pruning of stale tool output"),
    live("compact_at", or_zero(8_000, 2_000_000), "0", "summarize at this many tokens (0 = automatic)"),
    live("compact_cap", or_zero(8_000, 2_000_000), "0", "ceiling for the automatic compaction point (0 = none)"),
    live("working_set", or_zero(16_000, 2_000_000), "0", "hard limit on the context per request (0 = off)"),
    live("context_window", or_zero(1_000, 10_000_000), "0", "the model's window, when the provider doesn't say (0 = detect)"),
    live("output_cap", number(2_000, 200_000), "20000", "characters of tool output the model sees"),
    live("read_lines", number(50, 10_000), "2000", "lines a file read returns by default"),
    live("reminder_every", or_zero(1, 1_000), "20", "tool rounds between reminders of the request (0 = off)"),
    live("keepalive_min", or_zero(1, 1_440), "30", "minutes to keep the prompt cache warm while idle (0 = off)"),
    live("cache_ttl", Kind::Choice(&["default", "5m", "1h"]), "default", "Anthropic prompt cache lifetime"),
    live("cache_retention", Kind::Choice(&["default", "in_memory", "24h"]), "default", "OpenAI prompt cache retention"),
    live("wire", Kind::Choice(&["auto", "responses", "completions"]), "auto", "OpenAI wire protocol"),
    live("threads", Kind::Auto, "auto", "Anthropic message threads: send only new turns"),
    live("fallbacks", Kind::Auto, "auto", "Anthropic server-side model fallbacks"),
    live("eager_tools", Kind::Auto, "auto", "stream tool inputs as they are written"),
    live("theme", Kind::Text, "default", "colour theme from a mod (/theme lists them)"),
    live("reduced_motion", Kind::Toggle, "off", "still marks instead of spinners and animations"),
    live("expand_thinking", Kind::Toggle, "off", "show thinking blocks in full (ctrl+o)"),
    live("expand_tools", Kind::Toggle, "off", "show tool output in full (ctrl+e)"),
    live("discord", Kind::Toggle, "off", "show on Discord that you use atom: model, tokens, time and a link"),
    live("brave_api_key", Kind::Secret, "not set", "web search: Brave Search API key"),
    live("google_cse_key", Kind::Secret, "not set", "web search: Google Programmable Search key"),
    live("google_cse_cx", Kind::Text, "not set", "web search: Google Programmable Search engine id"),
    live("tavily_api_key", Kind::Secret, "not set", "web search: Tavily API key"),
    live("searx_url", Kind::Text, "not set", "web search: SearXNG URLs, separated by spaces"),
    live("stt_url", Kind::Text, "found by itself", "speech to text: your own OpenAI-compatible server"),
    live("stt_key", Kind::Secret, "not set", "speech to text: key for stt_url"),
    live("stt_model", Kind::Text, "the service's usual one", "speech to text: model"),
    live("stt_mic", Kind::Text, "the system's default", "speech to text: microphone, by a part of its name"),
    live("stt_context", Kind::Toggle, "on", "speech to text: use names and the last messages, so words come out right"),
    restart("scratch_dir", Kind::Text, "atom's data directory", "folder for scratchpads and other working files"),
];

pub fn find(key: &str) -> Option<&'static Setting> {
    // Mods were called plugins.
    let key = if key == "plugins" { "mods" } else { key };
    SETTINGS.iter().find(|s| s.key == key)
}

/// Settings a command-line flag decided for this process, with the flag.
static FLAGS: Mutex<Vec<(&str, &str)>> = Mutex::new(vec![]);

pub fn set_by_flag(key: &'static str, flag: &'static str) {
    FLAGS.lock().unwrap_or_else(|e| e.into_inner()).push((key, flag));
}

/// The flag or environment variable that wins over the saved value now.
pub fn overridden(key: &str) -> Option<&'static str> {
    if let Some((_, flag)) = FLAGS.lock().unwrap_or_else(|e| e.into_inner()).iter().find(|f| f.0 == key) {
        return Some(flag);
    }
    let var = match key {
        "reduced_motion" => "ATOM_REDUCED_MOTION",
        "brave_api_key" => "BRAVE_API_KEY",
        "google_cse_key" => "GOOGLE_CSE_KEY",
        "google_cse_cx" => "GOOGLE_CSE_CX",
        "tavily_api_key" => "TAVILY_API_KEY",
        "searx_url" => "SEARXNG_URL",
        _ => return None,
    };
    std::env::var_os(var).is_some_and(|v| !v.is_empty()).then_some(var)
}

/// A toggle's value in `raw`, or its default.
pub fn on(raw: &Value, key: &str) -> bool {
    raw[key].as_bool().unwrap_or_else(|| find(key).is_some_and(|s| s.default == "on"))
}

/// A number's value in `raw`, kept inside its limits.
pub fn get_number(raw: &Value, key: &str) -> Option<u64> {
    let n = raw[key].as_u64()?;
    match find(key)?.kind {
        Kind::Number { zero: true, .. } if n == 0 => Some(0),
        Kind::Number { min, max, .. } => Some(n.clamp(min, max)),
        _ => None,
    }
}

impl Setting {
    /// The saved value as text; None when the default applies.
    pub fn saved(&self, raw: &Value) -> Option<String> {
        Some(match &raw[self.key] {
            Value::Null => return None,
            Value::Bool(b) => if *b { "on" } else { "off" }.into(),
            // A reference to an environment variable isn't the secret itself.
            Value::String(s) if self.kind == Kind::Secret && !s.is_empty() && !s.starts_with('$') => "••••••".into(),
            Value::String(s) if s.is_empty() => return None,
            Value::String(s) => s.clone(),
            Value::Array(a) => a.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(" "),
            v => v.to_string(),
        })
    }

    /// Whether a hand-edited value has the wrong type, so the default applies.
    pub fn invalid(&self, raw: &Value) -> bool {
        let v = &raw[self.key];
        !v.is_null()
            && match self.kind {
                Kind::Toggle | Kind::Auto => !v.is_boolean(),
                Kind::Number { .. } => !v.is_u64(),
                Kind::Choice(all) => !v.as_str().is_some_and(|s| s.is_empty() || all.contains(&s)),
                Kind::Text | Kind::Secret => !v.is_string() && !(self.key == "searx_url" && v.is_array()),
            }
    }

    /// The value after the saved one, for settings that are picked, not typed.
    pub fn next(&self, raw: &Value) -> Option<String> {
        let all: &[&str] = match self.kind {
            Kind::Toggle => return Some(if on(raw, self.key) { "off" } else { "on" }.into()),
            Kind::Auto => &["auto", "on", "off"],
            Kind::Choice(all) => all,
            _ => return None,
        };
        let now = self.saved(raw).unwrap_or_else(|| self.default.into());
        let i = all.iter().position(|v| *v == now).map_or(0, |i| (i + 1) % all.len());
        Some(all[i].into())
    }

    /// Typed text as the value to save; null (nothing saved) for the default.
    pub fn parse(&self, text: &str) -> Res<Value> {
        let t = text.trim();
        if t.is_empty() || t == "default" {
            return Ok(Value::Null);
        }
        let low = t.to_ascii_lowercase();
        let bad = |want: String| Err(format!("{}: use {want}, or default", self.key));
        match self.kind {
            Kind::Auto if low == "auto" => Ok(Value::Null),
            Kind::Toggle | Kind::Auto => match low.as_str() {
                "on" | "true" | "yes" | "1" => Ok(true.into()),
                "off" | "false" | "no" | "0" => Ok(false.into()),
                _ => bad(if self.kind == Kind::Auto { "auto, on or off" } else { "on or off" }.into()),
            },
            Kind::Choice(all) if all.contains(&low.as_str()) => Ok(low.into()),
            Kind::Choice(all) => bad(all.iter().filter(|v| **v != "default").copied().collect::<Vec<_>>().join(", ")),
            Kind::Number { min, max, zero } => match t.replace('_', "").parse::<u64>() {
                Ok(n) if (min..=max).contains(&n) || (zero && n == 0) => Ok(n.into()),
                _ => bad(format!("{}a number from {min} to {max}", if zero { "0 or " } else { "" })),
            },
            Kind::Text if self.key == "searx_url" => {
                let urls: Vec<&str> = t.split([' ', ',']).filter(|u| !u.is_empty()).collect();
                if !urls.iter().all(|u| u.starts_with("http://") || u.starts_with("https://")) {
                    return bad("http(s) URLs".into());
                }
                Ok(if urls.len() == 1 { urls[0].into() } else { json!(urls) })
            }
            Kind::Text if self.key == "scratch_dir" => {
                let Some(dir) = config::scratch_setting(&json!({"scratch_dir": t})) else {
                    return bad("an absolute path or ~/…".into());
                };
                std::fs::create_dir_all(&dir).map_err(|e| format!("couldn't create {}: {e}", dir.display()))?;
                Ok(t.into())
            }
            Kind::Text | Kind::Secret => Ok(t.into()),
        }
    }
}

/// Saves one setting (null removes it) and leaves the rest of the file as it is.
/// An invalid file is an error and stays untouched.
pub fn save(key: &str, val: &Value) -> Res<()> {
    save_in(&config_path(), key, val)
}

fn save_in(path: &Path, key: &str, val: &Value) -> Res<()> {
    let mut raw = read_config(path)?;
    if let Some(o) = raw.as_object_mut() {
        if val.is_null() {
            o.remove(key);
        } else {
            o.insert(key.into(), val.clone());
        }
    }
    save_config(path, &raw)
}

/// Whether a typed line sets a secret, which mustn't reach the prompt history.
pub fn has_secret(line: &str) -> bool {
    let mut words = line.split_whitespace();
    words.next() == Some("/settings") && words.next().and_then(find).is_some_and(|s| s.kind == Kind::Secret) && words.next().is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saving_keeps_the_rest_of_the_file_and_survives_a_reload() {
        let dir = std::env::temp_dir().join(format!("atom-settings-{}", std::process::id()));
        let path = dir.join("config.json");
        let _ = std::fs::remove_dir_all(&dir);
        save_in(&path, "lsp", &json!(false)).unwrap();
        assert_eq!(read_config(&path).unwrap(), json!({"lsp": false}));

        std::fs::write(&path, r#"{"auth":"openai","providers":{"x":{"api_key":"k"}},"custom":1}"#).unwrap();
        save_in(&path, "read_lines", &json!(500)).unwrap();
        let raw = read_config(&path).unwrap();
        assert_eq!(raw, json!({"auth": "openai", "providers": {"x": {"api_key": "k"}}, "custom": 1, "read_lines": 500}));
        save_in(&path, "read_lines", &Value::Null).unwrap();
        assert!(read_config(&path).unwrap()["read_lines"].is_null());

        // The setting from when mods were called plugins still counts.
        std::fs::write(&path, r#"{"plugins":false}"#).unwrap();
        assert_eq!(read_config(&path).unwrap(), json!({"mods": false}));
        assert_eq!(find("plugins").unwrap().key, "mods");

        // An invalid file is reported and left alone.
        std::fs::write(&path, "{ \"lsp\": ").unwrap();
        let e = save_in(&path, "lsp", &json!(true)).unwrap_err();
        assert!(e.contains("couldn't parse"), "{e}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{ \"lsp\": ");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn values_are_checked_and_defaults_apply() {
        let get = |k: &str| find(k).unwrap();
        assert_eq!(get("lsp").parse("off"), Ok(json!(false)));
        assert!(get("lsp").parse("maybe").unwrap_err().contains("on or off"));
        assert_eq!(get("read_lines").parse("10"), Err("read_lines: use a number from 50 to 10000, or default".into()));
        assert_eq!(get("compact_at").parse("0"), Ok(json!(0)));
        assert!(get("compact_at").parse("5").is_err());
        assert_eq!(get("effort").parse("HIGH"), Ok(json!("high")));
        assert_eq!(get("effort").parse("default"), Ok(Value::Null));
        assert_eq!(get("threads").parse("auto"), Ok(Value::Null));
        assert!(get("scratch_dir").parse("relative/dir").is_err());

        let none = json!({});
        assert!(on(&none, "lsp") && on(&none, "mods") && !on(&none, "auto_accept") && !on(&none, "sandbox"));
        assert_eq!(get("lsp").next(&none).as_deref(), Some("off"));
        assert_eq!(get("context_mode").next(&json!({"context_mode": "cache"})).as_deref(), Some("auto"));
        assert_eq!(get("model").next(&none), None);
        assert_eq!(get_number(&json!({"read_lines": 1}), "read_lines"), Some(50));
        assert!(get("lsp").invalid(&json!({"lsp": "yes"})) && !get("lsp").invalid(&none));
    }

    #[test]
    fn secrets_are_hidden() {
        let brave = find("brave_api_key").unwrap();
        assert!(!brave.saved(&json!({"brave_api_key": "abc123"})).unwrap().contains("abc"));
        assert!(has_secret("/settings brave_api_key abc123"));
        assert!(!has_secret("/settings brave_api_key") && !has_secret("/settings lsp off"));
    }
}
