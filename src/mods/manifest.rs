//! What a mod may contain. Everything is checked here, before it is installed or loaded.
use crate::{Res, settings};
use serde_json::{Value, json};
use std::collections::BTreeMap;

/// Most entries in one section of a manifest.
const MAX_ENTRIES: usize = 32;
/// Longest instructions or skill text, in bytes.
const MAX_TEXT: usize = 24 * 1024;

/// The colours a theme can change.
pub const COLORS: [&str; 18] = [
    "glow", "accent", "text", "muted", "faint", "cyan", "blue", "deep", "pink", "red", "green", "yellow", "panel", "select", "card", "diff_add",
    "diff_del", "diff_hunk",
];

/// What happens in a session that a hook can answer.
pub const EVENTS: [&str; 7] = ["session_start", "turn_start", "tool_start", "tool_end", "turn_end", "ask", "error"];

/// The words a header or footer template can contain, in braces.
pub const FIELDS: [&str; 9] = ["model", "effort", "cwd", "branch", "context", "cache", "cost", "session", "status"];

/// Settings a mod can't touch: secrets are refused by kind, these because they decide what runs or where files go.
const PROTECTED: [&str; 5] = ["auto_accept", "sandbox", "mods", "scratch_dir", "searx_url"];

pub type Rgb = (u8, u8, u8);
pub type Theme = BTreeMap<String, Rgb>;

pub(super) fn identifier(s: &str) -> Res<&str> {
    let device = matches!(s, "con" | "prn" | "aux" | "nul") || (s.len() == 4 && (s.starts_with("com") || s.starts_with("lpt")) && s.as_bytes()[3].is_ascii_digit());
    if s.len() > 24
        || !s.starts_with(|c: char| c.is_ascii_lowercase())
        || s.ends_with('_')
        || s.contains("__")
        || !s.bytes().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_')
        || device
    {
        return Err(format!("invalid identifier {s:?}, use 1–24 lowercase letters, digits and single internal underscores, starting with a letter"));
    }
    Ok(s)
}

fn fields(v: &Value, allowed: &[&str]) -> Res<()> {
    for k in v.as_object().ok_or("expected an object")?.keys() {
        if !allowed.contains(&k.as_str()) {
            return Err(format!("unknown field {k:?}, expected {}", allowed.join(", ")));
        }
    }
    Ok(())
}

/// One line of text of at most `max` characters.
fn line(v: &Value, key: &str, max: usize) -> Res<String> {
    let s = v[key].as_str().ok_or_else(|| format!("missing or invalid string {key:?}"))?;
    if s.trim().is_empty() || s.chars().any(char::is_control) || s.chars().count() > max {
        return Err(format!("{key:?} must be one line of 1–{max} characters"));
    }
    Ok(s.into())
}

fn optional_line(v: &Value, key: &str, max: usize) -> Res<Option<String>> {
    if v[key].is_null() { Ok(None) } else { line(v, key, max).map(Some) }
}

/// Text of any length up to `MAX_TEXT`: a string, or an array of its lines.
fn text(v: &Value, key: &str) -> Res<String> {
    let bad = || format!("missing or invalid text {key:?}, use a string or an array of lines");
    let s = match &v[key] {
        Value::String(s) => s.clone(),
        Value::Array(a) => a.iter().map(Value::as_str).collect::<Option<Vec<_>>>().ok_or_else(bad)?.join("\n"),
        _ => return Err(bad()),
    };
    if s.trim().is_empty() || s.chars().any(|c| c.is_control() && !matches!(c, '\n' | '\t')) {
        return Err(format!("empty or invalid text in {key:?}"));
    }
    if s.len() > MAX_TEXT {
        return Err(format!("{key:?} is longer than {} KiB", MAX_TEXT / 1024));
    }
    Ok(s)
}

fn flag(v: &Value, key: &str) -> Res<bool> {
    if v[key].is_null() { Ok(false) } else { v[key].as_bool().ok_or_else(|| format!("{key:?} must be true or false")) }
}

fn number(v: &Value, key: &str, default: u64, range: std::ops::RangeInclusive<u64>) -> Res<u64> {
    let n = if v[key].is_null() { Some(default) } else { v[key].as_u64() };
    n.filter(|n| range.contains(n)).ok_or_else(|| format!("{key} must be {}–{} seconds", range.start(), range.end()))
}

fn object<'a>(m: &'a Value, key: &str) -> Res<Vec<(&'a String, &'a Value)>> {
    let Some(value) = m.get(key) else { return Ok(vec![]) };
    let obj = value.as_object().ok_or_else(|| format!("{key} must be an object"))?;
    if obj.len() > MAX_ENTRIES {
        return Err(format!("too many entries in {key} (maximum {MAX_ENTRIES})"));
    }
    Ok(obj.iter().collect())
}

/// The entries of a section whose keys become part of a name.
fn named<'a>(m: &'a Value, key: &str) -> Res<Vec<(&'a String, &'a Value)>> {
    let list = object(m, key)?;
    for (k, _) in &list {
        identifier(k)?;
    }
    Ok(list)
}

pub enum Action {
    /// Text for the composer, or sent at once.
    Prompt { text: String, send: bool },
    /// A shell command the user runs; its output joins the conversation like `!cmd`.
    Run(String),
    /// Slash commands, one after the other.
    Do(Vec<String>),
}

pub struct Command {
    pub description: String,
    pub action: Action,
}

impl Command {
    fn parse(v: &Value) -> Res<Self> {
        fields(v, &["description", "prompt", "send", "run", "do"])?;
        let action = match (v.get("prompt"), v.get("run"), v.get("do")) {
            (Some(_), None, None) => {
                let prompt = text(v, "prompt")?.trim().to_string();
                // The expanded draft must always be ordinary chat input.
                if prompt.starts_with(['!', '/']) || prompt.starts_with("{{args}}") {
                    return Err("start prompt templates with plain text".into());
                }
                Action::Prompt { text: prompt, send: flag(v, "send")? }
            }
            (None, Some(_), None) => Action::Run(text(v, "run")?),
            (None, None, Some(steps)) => {
                let steps: Vec<String> = match steps {
                    Value::String(s) => vec![s.clone()],
                    Value::Array(a) => a.iter().filter_map(|s| s.as_str().map(String::from)).collect(),
                    _ => vec![],
                };
                if steps.is_empty() || steps.len() > 8 || steps.iter().any(|s| s.len() < 2 || !s.starts_with('/') || s.chars().any(char::is_control)) {
                    return Err("\"do\" takes 1–8 slash commands, such as \"/effort high\"".into());
                }
                Action::Do(steps)
            }
            _ => return Err("a command needs exactly one of prompt, run and do".into()),
        };
        Ok(Self { description: line(v, "description", 200)?, action })
    }

    /// Whether text typed after the command means anything to it.
    pub fn takes_args(&self) -> bool {
        match &self.action {
            Action::Prompt { .. } => true,
            Action::Run(script) => script.contains("P_ARGS"),
            Action::Do(_) => false,
        }
    }
}

/// A prompt with the user's words in it.
pub fn expand(prompt: &str, args: &str) -> String {
    if prompt.contains("{{args}}") {
        prompt.replace("{{args}}", args)
    } else if args.is_empty() {
        prompt.into()
    } else {
        format!("{prompt}\n\n{args}")
    }
}

pub struct Tool {
    pub(super) def: Value,
    pub command: String,
    pub timeout: u64,
    params: Vec<String>,
}

impl Tool {
    fn parse(name: &str, v: &Value) -> Res<Self> {
        fields(v, &["description", "command", "timeout", "params"])?;
        let mut props = json!({});
        let mut params = vec![];
        for (p, _) in named(v, "params")? {
            props[p] = json!({"type": "string", "description": line(&v["params"], p, 400)?});
            params.push(p.clone());
        }
        let def = json!({"name": name, "description": line(v, "description", 1000)?,
            "input_schema": {"type": "object", "properties": props, "required": params, "additionalProperties": false}});
        Ok(Self { def, command: text(v, "command")?, timeout: number(v, "timeout", 120, 1..=600)?, params })
    }

    pub fn script(&self, input: &Value) -> Res<String> {
        let args = input.as_object().ok_or("expected an argument object")?;
        for key in args.keys() {
            if !self.params.contains(key) {
                return Err(format!("unknown parameter {key:?}"));
            }
        }
        for key in &self.params {
            if !input[key].as_str().is_some_and(|s| !s.contains('\0')) {
                return Err(format!("expected string parameter {key}"));
            }
        }
        Ok(crate::tools::parameterized_script(&self.command, self.params.iter().map(String::as_str), input))
    }
}

/// Something to do when an event happens: say a line, run a command, or both.
#[derive(Clone)]
pub struct Hook {
    /// The mod it comes from.
    pub id: String,
    pub toast: Option<String>,
    pub run: Option<String>,
    /// Show the command's first line of output.
    pub show: bool,
    /// `tool_start`: anything but success stops the tool.
    pub block: bool,
    /// `tool_end`: the model sees the command's output after the tool's.
    pub feedback: bool,
    /// The tools it is for; empty means all.
    tools: Vec<String>,
    pub timeout: u64,
}

impl Hook {
    fn parse(id: &str, event: &str, v: &Value) -> Res<Self> {
        let mut hook = Self { id: id.into(), toast: None, run: None, show: false, block: false, feedback: false, tools: vec![], timeout: 10 };
        if v.is_string() {
            hook.toast = Some(line(&json!({"toast": v}), "toast", 120)?);
            return Ok(hook);
        }
        fields(v, &["toast", "run", "show", "block", "feedback", "tools", "timeout"])?;
        hook.toast = optional_line(v, "toast", 120)?;
        hook.run = v.get("run").map(|_| text(v, "run")).transpose()?;
        (hook.show, hook.block, hook.feedback) = (flag(v, "show")?, flag(v, "block")?, flag(v, "feedback")?);
        hook.timeout = number(v, "timeout", 10, 1..=600)?;
        if hook.toast.is_none() && hook.run.is_none() {
            return Err(format!("the {event} hook needs toast or run"));
        }
        if (hook.show || hook.block || hook.feedback) && hook.run.is_none() {
            return Err("show, block and feedback need run".into());
        }
        if hook.block && event != "tool_start" {
            return Err("only tool_start hooks can block".into());
        }
        if hook.feedback && event != "tool_end" {
            return Err("only tool_end hooks can give feedback".into());
        }
        if let Some(list) = v.get("tools") {
            if !event.starts_with("tool_") {
                return Err("only tool hooks can name tools".into());
            }
            hook.tools = list.as_array().into_iter().flatten().filter_map(|t| t.as_str().map(String::from)).collect();
            if hook.tools.is_empty() || list.as_array().is_some_and(|a| a.len() != hook.tools.len()) {
                return Err("tools must be a list of tool names, such as [\"edit\", \"mcp__*\"]".into());
            }
        }
        Ok(hook)
    }

    pub fn wants(&self, tool: &str) -> bool {
        self.tools.is_empty() || self.tools.iter().any(|t| t.strip_suffix('*').map_or(t == tool, |start| tool.starts_with(start)))
    }
}

pub struct Skill {
    pub description: String,
    pub text: String,
}

/// Something shown from a command's output, run again every so often.
#[derive(Clone)]
pub struct Status {
    pub run: String,
    pub every: u64,
}

/// How the interface looks and speaks, besides its colours.
#[derive(Default)]
pub struct Look {
    pub brand: Option<String>,
    pub mark: Option<String>,
    pub prompt: Option<String>,
    pub placeholder: Option<String>,
    pub thinking: Option<String>,
    pub header: Option<String>,
    pub footer: Option<String>,
    pub spinner: Vec<String>,
    pub status: Option<Status>,
}

const LOOK: [&str; 9] = ["brand", "mark", "prompt", "placeholder", "thinking", "header", "footer", "spinner", "status"];

impl Look {
    fn parse(v: &Value) -> Res<Self> {
        fields(v, &LOOK)?;
        let glyph = |v: &Value, key: &str| -> Res<Option<String>> {
            let s = optional_line(v, key, 1)?;
            if s.as_deref().is_some_and(|s| unicode_width::UnicodeWidthStr::width(s) != 1) {
                return Err(format!("{key:?} must be one character, one column wide"));
            }
            Ok(s)
        };
        let template = |key: &str| -> Res<Option<String>> {
            let t = optional_line(v, key, 200)?;
            for part in t.iter().flat_map(|t| t.split('{').skip(1)) {
                let name = part.split('}').next().unwrap_or("");
                if !FIELDS.contains(&name) {
                    return Err(format!("unknown {{{name}}} in {key:?}, use {}", FIELDS.map(|f| format!("{{{f}}}")).join(" ")));
                }
            }
            Ok(t)
        };
        let mut spinner = vec![];
        if let Some(frames) = v.get("spinner") {
            for f in frames.as_array().filter(|a| (1..=60).contains(&a.len())).ok_or("spinner must be a list of 1–60 characters")? {
                spinner.push(glyph(&json!({"spinner": f}), "spinner")?.ok_or("spinner must be a list of 1–60 characters")?);
            }
        }
        let status = match v.get("status") {
            None => None,
            Some(s) => {
                fields(s, &["run", "every"])?;
                Some(Status { run: text(s, "run")?, every: number(s, "every", 30, 2..=3600)? })
            }
        };
        let mut look = Self {
            brand: optional_line(v, "brand", 16)?,
            mark: glyph(v, "mark")?,
            prompt: glyph(v, "prompt")?,
            placeholder: optional_line(v, "placeholder", 120)?,
            thinking: optional_line(v, "thinking", 40)?,
            header: template("header")?,
            footer: template("footer")?,
            spinner,
            status,
        };
        let uses = |t: &Option<String>| t.as_ref().is_some_and(|t| t.contains("{status}"));
        if look.status.is_none() && (uses(&look.header) || uses(&look.footer)) {
            return Err("{status} needs a \"status\" command in ui".into());
        }
        // A status nobody placed goes to the header.
        if look.status.is_some() && !uses(&look.header) && !uses(&look.footer) {
            look.header = Some(look.header.map_or("{status}".into(), |h| format!("{h} · {{status}}")));
        }
        Ok(look)
    }

    fn names(&self) -> Vec<&'static str> {
        let given = [
            self.brand.is_some(),
            self.mark.is_some(),
            self.prompt.is_some(),
            self.placeholder.is_some(),
            self.thinking.is_some(),
            self.header.is_some(),
            self.footer.is_some(),
            !self.spinner.is_empty(),
            self.status.is_some(),
        ];
        LOOK.into_iter().zip(given).filter(|(_, g)| *g).map(|(n, _)| n).collect()
    }
}

fn theme(v: &Value) -> Res<Theme> {
    let mut out = Theme::new();
    for (k, v) in v.as_object().ok_or("a theme must be an object")? {
        let c = v.as_str().unwrap_or("").trim_start_matches('#');
        if !COLORS.contains(&k.as_str()) || c.len() != 6 || !c.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(format!("theme: {k:?}: expected one of {} in #RRGGBB", COLORS.join(", ")));
        }
        let [_, r, g, b] = u32::from_str_radix(c, 16).map_err(|e| e.to_string())?.to_be_bytes();
        out.insert(k.clone(), (r, g, b));
    }
    if out.is_empty() { Err("a theme needs at least one colour".into()) } else { Ok(out) }
}

/// A key as written in a manifest, in the form `tui` gives the ones pressed: `ctrl+t`, `alt+shift+x`, `f6`.
fn key(name: &str) -> Res<String> {
    let low = name.to_ascii_lowercase();
    let mut parts: Vec<&str> = low.split('+').collect();
    let last = parts.pop().unwrap_or("");
    let has = |m: &str| parts.contains(&m);
    let (ctrl, alt, shift) = (has("ctrl"), has("alt"), has("shift"));
    let function = last.strip_prefix('f').and_then(|n| n.parse::<u8>().ok()).is_some_and(|n| (1..=12).contains(&n));
    let letter = last.len() == 1 && last.bytes().all(|b| b.is_ascii_graphic());
    let mods = usize::from(ctrl) + usize::from(alt) + usize::from(shift);
    // Ctrl+Alt is AltGr on many layouts, and types text.
    if mods != parts.len() || !(function || letter && (ctrl != alt)) || (letter && shift && !last.as_bytes()[0].is_ascii_lowercase()) {
        return Err(format!("invalid key {name:?}, use ctrl+ or alt+ and a character, or f1–f12"));
    }
    if ctrl && matches!(last, "c" | "d" | "i" | "j" | "m" | "h" | "[") {
        return Err(format!("{name:?} is reserved: atom or the terminal needs it"));
    }
    Ok(format!("{}{}{}{last}", if ctrl { "ctrl+" } else { "" }, if alt { "alt+" } else { "" }, if shift { "shift+" } else { "" }))
}

/// A mod's own default for one of atom's settings, checked like a typed value.
fn setting(name: &str, v: &Value) -> Res<Value> {
    let s = settings::find(name).ok_or_else(|| format!("no setting named {name:?}"))?;
    if s.kind == settings::Kind::Secret || PROTECTED.contains(&s.key) {
        return Err(format!("mods can't change {name}"));
    }
    let typed = match v {
        Value::Bool(b) => if *b { "on" } else { "off" }.to_string(),
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        _ => return Err(format!("{name}: expected a string, a number, true or false")),
    };
    s.parse(&typed)
}

pub struct Package {
    pub id: String,
    pub version: String,
    pub description: String,
    pub commands: BTreeMap<String, Command>,
    pub tools: BTreeMap<String, Tool>,
    pub themes: BTreeMap<String, Theme>,
    pub hooks: BTreeMap<String, Vec<Hook>>,
    pub keys: BTreeMap<String, String>,
    pub look: Look,
    pub instructions: Option<String>,
    pub skills: BTreeMap<String, Skill>,
    pub settings: BTreeMap<String, Value>,
}

impl Package {
    pub fn parse(m: &Value) -> Res<Self> {
        fields(
            m,
            &[
                "api", "name", "version", "description", "commands", "tools", "theme", "themes", "hooks", "keys", "ui", "instructions", "skills",
                "settings",
            ],
        )?;
        if m["api"] != 1 {
            return Err("expected mod api 1".into());
        }
        let id = identifier(m["name"].as_str().ok_or("missing or invalid string \"name\"")?)?;
        // Tools were called plugin__… before mods had their name.
        let renamed = |s: String| s.replace(&format!("plugin__{id}__"), &format!("mod__{id}__"));

        let mut commands = BTreeMap::new();
        for (k, v) in named(m, "commands")? {
            let mut c = Command::parse(v).map_err(|e| format!("command {k}: {e}"))?;
            if let Action::Prompt { text, .. } = &mut c.action {
                *text = renamed(std::mem::take(text));
            }
            commands.insert(format!("{id}:{k}"), c);
        }
        let mut tools = BTreeMap::new();
        for (k, v) in named(m, "tools")? {
            let name = format!("mod__{id}__{k}");
            let tool = Tool::parse(&name, v).map_err(|e| format!("tool {k}: {e}"))?;
            tools.insert(name, tool);
        }
        let mut themes = BTreeMap::new();
        if let Some(v) = m.get("theme") {
            themes.insert(id.to_string(), theme(v)?);
        }
        for (k, v) in named(m, "themes")? {
            themes.insert(format!("{id}:{k}"), theme(v)?);
        }
        let mut hooks = BTreeMap::new();
        for (event, v) in object(m, "hooks")? {
            if !EVENTS.contains(&event.as_str()) {
                return Err(format!("unknown hook {event:?}, expected {}", EVENTS.join(", ")));
            }
            let list = v.as_array().map_or(std::slice::from_ref(v), Vec::as_slice);
            if list.is_empty() || list.len() > MAX_ENTRIES {
                return Err(format!("{event}: use 1–{MAX_ENTRIES} hooks"));
            }
            let list: Vec<Hook> = list.iter().map(|v| Hook::parse(id, event, v)).collect::<Res<_>>().map_err(|e| format!("hook {event}: {e}"))?;
            hooks.insert(event.clone(), list);
        }
        let mut keys = BTreeMap::new();
        for (k, _) in object(m, "keys")? {
            keys.insert(key(k)?, text(&m["keys"], k)?);
        }
        let mut skills = BTreeMap::new();
        for (k, v) in named(m, "skills")? {
            fields(v, &["description", "text"]).map_err(|e| format!("skill {k}: {e}"))?;
            skills.insert(format!("{id}-{k}"), Skill { description: line(v, "description", 200)?, text: renamed(text(v, "text")?) });
        }
        let mut settings = BTreeMap::new();
        for (k, v) in object(m, "settings")? {
            settings.insert(k.clone(), setting(k, v)?);
        }
        let pkg = Self {
            id: id.into(),
            version: line(m, "version", 40)?,
            description: line(m, "description", 200)?,
            commands,
            tools,
            themes,
            hooks,
            keys,
            look: m.get("ui").map_or(Ok(Look::default()), Look::parse).map_err(|e| format!("ui: {e}"))?,
            instructions: m.get("instructions").map(|_| text(m, "instructions")).transpose()?.map(renamed),
            skills,
            settings,
        };
        if pkg.contents().is_empty() {
            return Err("this mod does nothing yet: add commands, tools, themes, hooks, keys, ui, instructions, skills or settings".into());
        }
        Ok(pkg)
    }

    /// Everything the mod adds, by name.
    fn contents(&self) -> Vec<String> {
        let mut names: Vec<String> = self.commands.keys().map(|n| format!("/{n}")).collect();
        names.extend(self.tools.keys().cloned());
        names.extend(self.themes.keys().map(|t| format!("/theme {t}")));
        for (event, list) in &self.hooks {
            let does = |f: fn(&Hook) -> bool| list.iter().any(f);
            let what = if does(|h| h.block) {
                " (runs a command, can block)"
            } else if does(|h| h.run.is_some()) {
                " (runs a command)"
            } else {
                ""
            };
            names.push(format!("hook:{event}{what}"));
        }
        names.extend(self.keys.keys().map(|k| format!("key:{k}")));
        let look = self.look.names();
        if !look.is_empty() {
            names.push(format!("ui:{}", look.join(",")));
        }
        names.extend(self.instructions.as_ref().map(|_| "instructions".into()));
        names.extend(self.skills.keys().map(|s| format!("skill:{s}")));
        names.extend(self.settings.keys().map(|s| format!("setting:{s}")));
        names
    }

    pub fn summary(&self) -> String {
        format!("{} {} · {}\n    {}", self.id, self.version, self.description, self.contents().join("  "))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(extra: Value) -> Res<Package> {
        let mut m = json!({"api": 1, "name": "x", "version": "1", "description": "test"});
        m.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        Package::parse(&m)
    }

    #[test]
    fn names_are_strict() {
        for name in ["", "A", "two__names", "../outside", "x/y", "1st", "x_", "aux", "com1"] {
            assert!(identifier(name).is_err(), "{name}");
        }
    }

    #[test]
    fn every_section_is_checked() {
        for bad in [
            json!({}),
            json!({"api": 2, "instructions": "a"}),
            json!({"unexpected": true, "instructions": "a"}),
            json!({"tools": []}),
            json!({"tools": {}, "commands": {}}),
            json!({"tools": {"t": {"command": "ls", "description": "files", "timeout": 0}}}),
            json!({"tools": {"t": {"command": "ls", "description": "files", "params": {"bad-name": "path"}}}}),
            json!({"commands": {"c": {"description": "d", "prompt": "/exit"}}}),
            json!({"commands": {"c": {"description": "d", "prompt": "  !echo hello"}}}),
            json!({"commands": {"c": {"description": "d", "prompt": "{{args}}"}}}),
            json!({"commands": {"c": {"description": "d", "prompt": "a\u{1b}b"}}}),
            json!({"commands": {"c": {"description": "d", "prompt": "a", "run": "b"}}}),
            json!({"commands": {"c": {"description": "d", "do": ["echo"]}}}),
            json!({"theme": {"accent": "red"}}),
            json!({"theme": {"nope": "#ffffff"}}),
            json!({"hooks": {"turn_end": "bad\u{1b}"}}),
            json!({"hooks": {"nope": "hi"}}),
            json!({"hooks": {"turn_end": {"run": "true", "block": true}}}),
            json!({"hooks": {"tool_start": {"toast": "x", "block": true}}}),
            json!({"hooks": {"turn_end": {"run": "true", "tools": ["bash"]}}}),
            json!({"hooks": {"tool_end": {"run": "true", "tools": [1]}}}),
            json!({"keys": {"x": "/help"}}),
            json!({"keys": {"ctrl+c": "/help"}}),
            json!({"keys": {"ctrl+alt+e": "/help"}}),
            json!({"ui": {"spinner": ["ab"]}}),
            json!({"ui": {"mark": "漢"}}),
            json!({"ui": {"header": "{nope}"}}),
            json!({"ui": {"footer": "{status}"}}),
            json!({"settings": {"auto_accept": true}}),
            json!({"settings": {"brave_api_key": "k"}}),
            json!({"settings": {"scratch_dir": "/tmp/x"}}),
            json!({"settings": {"nope": 1}}),
            json!({"settings": {"effort": "huge"}}),
            json!({"skills": {"s": {"description": "d"}}}),
        ] {
            assert!(parse(bad.clone()).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_full_mod_parses() {
        let p = parse(json!({
            "commands": {
                "go": {"description": "d", "prompt": ["Use plugin__x__t.", "On {{args}}"], "send": true},
                "sh": {"description": "d", "run": "echo $P_ARGS"},
                "calm": {"description": "d", "do": ["/theme x:day", "/effort low"]}
            },
            "tools": {"t": {"description": "d", "command": "ls"}},
            "theme": {"accent": "#0a0b0c"},
            "themes": {"day": {"glow": "ffffff"}},
            "hooks": {"tool_start": [{"run": "exit 1", "block": true, "tools": ["ba*"]}, "hi"]},
            "keys": {"Shift+Alt+X": "/x:calm", "F6": "!date"},
            "ui": {"status": {"run": "date"}, "brand": "hal", "spinner": ["a", "b"]},
            "instructions": ["one", "two"],
            "skills": {"s": {"description": "d", "text": "# S"}},
            "settings": {"theme": "x", "lsp": false, "read_lines": 500}
        }))
        .unwrap();
        let Action::Prompt { text, send: true } = &p.commands["x:go"].action else { panic!() };
        assert_eq!(expand(text, "a.rs"), "Use mod__x__t.\nOn a.rs");
        assert_eq!(p.themes["x"]["accent"], (10, 11, 12));
        assert!(p.themes.contains_key("x:day"));
        assert!(p.hooks["tool_start"][0].wants("bash") && !p.hooks["tool_start"][0].wants("edit") && p.hooks["tool_start"][1].wants("edit"));
        assert_eq!(p.keys.keys().collect::<Vec<_>>(), ["alt+shift+x", "f6"]);
        assert_eq!(p.look.header.as_deref(), Some("{status}"));
        assert_eq!(p.instructions.as_deref(), Some("one\ntwo"));
        assert_eq!(p.settings["lsp"], json!(false));
        let s = p.summary();
        assert!(s.contains("hook:tool_start (runs a command, can block)") && s.contains("skill:x-s"), "{s}");
    }

    #[test]
    fn tools_take_only_their_parameters() {
        let p = parse(json!({"tools": {"greet": {"description": "d", "command": "echo \"$P_NAME\"", "params": {"name": "Who"}}}})).unwrap();
        let tool = &p.tools["mod__x__greet"];
        assert_eq!(tool.def["input_schema"]["required"], json!(["name"]));
        assert!(crate::tools::needs_ok("mod__x__greet", &json!({})) && crate::tools::needs_ok("plugin__x__greet", &json!({})));
        for bad in [json!({}), json!({"name": true}), json!({"name": "x", "extra": "y"}), json!({"name": "a\0b"})] {
            assert!(tool.script(&bad).is_err());
        }
        let script = tool.script(&json!({"name": "O'Brien"})).unwrap();
        assert!(script.contains("P_NAME=") || script.contains("P_NAME ="));
        assert!(script.ends_with(&tool.command));
    }
}
