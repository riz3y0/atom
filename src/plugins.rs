//! Commands and tools share a snapshot. Only explicit, idle TUI actions
//! refresh it, so editing a file cannot swap a command after approval.
use crate::{Res, config};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    sync::{Arc, OnceLock, RwLock},
};

const HELP: &str = "atom plugins
  browse [QUERY]        find bundled plugins · install @name or github:owner/repo[/path]@ref
  list                  show installed plugins
  init NAME             create NAME/atom-plugin.json
  validate PATH         check a directory or JSON manifest
  install PATH          copy a plugin into your config, disabled
  update PATH           replace an installed plugin and disable it for review
  show NAME             inspect the installed manifest
  enable NAME           trust and activate a plugin for future sessions
  disable NAME          deactivate a plugin for future sessions
  remove NAME           delete the installed copy";

const LIMIT: usize = 128 * 1024;
static SESSION: OnceLock<RwLock<Arc<Registry>>> = OnceLock::new();

pub fn session() -> Arc<Registry> {
    SESSION.get_or_init(RwLock::default).read().unwrap().clone()
}

pub fn start(disabled: bool) {
    let registry = if disabled {
        Registry {
            disabled: true,
            lines: vec!["Plugins disabled for this session (--no-plugins)".into()],
            ..Registry::default()
        }
    } else {
        Registry::load(&directory())
    };
    SESSION
        .set(RwLock::new(Arc::new(registry)))
        .unwrap_or_else(|_| panic!("plugin registry already initialized"));
}

pub const ACTIONS: &[(&str, &str, bool)] = &[
    ("browse", "search bundled plugins", false),
    ("list", "show installed plugins", false),
    ("init", "create a starter folder · NAME", true),
    ("validate", "check a manifest · PATH", true),
    ("install", "install a disabled copy · PATH", true),
    ("show", "inspect a manifest · NAME", true),
    ("enable", "trust and load a plugin · NAME", true),
    ("disable", "unload a plugin · NAME", true),
    ("update", "replace and disable for review · PATH", true),
    ("remove", "delete the installed copy · NAME", true),
    ("reload", "refresh plugins from disk", false),
    ("help", "show usage", false),
];

fn parse_input(input: &str) -> Vec<String> {
    let input = input.trim();
    let (op, arg) = input.split_once(char::is_whitespace).unwrap_or((input, ""));
    let mut args = vec![op.to_string()];
    let arg = arg.trim();
    if !arg.is_empty() {
        let path = arg
            .strip_prefix('"')
            .and_then(|v| v.strip_suffix('"'))
            .or_else(|| arg.strip_prefix('\'').and_then(|v| v.strip_suffix('\'')))
            .unwrap_or(arg);
        args.push(path.to_string());
    }
    args
}

pub fn interactive(input: &str, busy: bool) -> Res<String> {
    let args = parse_input(input);
    let op = args[0].as_str();
    if matches!(op, "" | "list") && args.len() == 1 {
        return Ok(format!(
            "{}\n/plugins help · /plugins reload",
            session().listing()
        ));
    }
    if matches!(op, "help" | "-h" | "--help") {
        return Ok(ACTIONS
            .iter()
            .map(|(name, desc, _)| format!("/plugins {name:<9} {desc}"))
            .collect::<Vec<_>>()
            .join("\n"));
    }
    let refresh = matches!(
        op,
        "reload" | "install" | "enable" | "disable" | "update" | "remove"
    );
    if refresh && session().disabled {
        return Err("Plugins are disabled. Restart without --no-plugins to manage them.".into());
    }
    if busy && (refresh || op == "init") {
        return Err("Wait for active work to finish before changing plugins.".into());
    }
    let dir = directory();
    let output = if op == "reload" && args.len() == 1 {
        "Reloaded plugins".to_string()
    } else {
        manage(&dir, &args).map_err(|e| {
            if e == HELP {
                "Usage: /plugins help".into()
            } else {
                e
            }
        })?
    };
    if !refresh {
        return Ok(output);
    }
    let mut next = Registry::load(&dir);
    next.generation = session().generation.wrapping_add(1);
    let listing = next.listing();
    *SESSION.get().unwrap().write().unwrap() = Arc::new(next);
    let msg = match op {
        "enable" | "disable" => format!("{} {op}d", args[1]),
        "install" | "update" => output.replace("atom plugins ", "/plugins "),
        _ => output,
    };
    Ok(format!("{msg}\n{listing}"))
}

fn directory() -> PathBuf {
    config::config_dir().join("plugins")
}

pub fn is_tool(name: &str) -> bool {
    name.starts_with("plugin__")
}

fn identifier(s: &str) -> Res<&str> {
    if s.len() > 24
        || !s.starts_with(|c: char| c.is_ascii_lowercase())
        || s.ends_with('_')
        || s.contains("__")
        || !s
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_')
        || matches!(s, "con" | "prn" | "aux" | "nul")
        || (s.len() == 4
            && (s.starts_with("com") || s.starts_with("lpt"))
            && s.as_bytes()[3].is_ascii_digit())
    {
        return Err(format!(
            "invalid identifier {s:?}, use 1–24 lowercase letters, digits and single internal underscores, starting with a letter"
        ));
    }
    Ok(s)
}

fn fields(v: &Value, allowed: &[&str]) -> Res<()> {
    for k in v.as_object().ok_or("expected an object")?.keys() {
        if !allowed.contains(&k.as_str()) {
            return Err(format!("unknown field {k:?}"));
        }
    }
    Ok(())
}

fn string<'a>(v: &'a Value, key: &str) -> Res<&'a str> {
    let s = v[key]
        .as_str()
        .ok_or_else(|| format!("missing or invalid string {key:?}"))?;
    if s.trim().is_empty()
        || s.chars().any(|c| {
            c.is_control() && !(matches!(key, "command" | "prompt") && matches!(c, '\n' | '\t'))
        })
    {
        return Err(format!("empty or invalid text in {key:?}"));
    }
    Ok(s)
}

fn entries<'a>(m: &'a Value, key: &str) -> Res<Vec<(&'a String, &'a Value)>> {
    let Some(value) = m.get(key) else {
        return Ok(vec![]);
    };
    let obj = value
        .as_object()
        .ok_or_else(|| format!("{key} must be an object"))?;
    if obj.len() > 32 {
        return Err(format!("too many entries in {key} (maximum 32)"));
    }
    for k in obj.keys() {
        identifier(k)?;
    }
    Ok(obj.iter().collect())
}

pub struct Command {
    pub description: String,
    prompt: String,
}

impl Command {
    pub fn expand(&self, args: &str) -> String {
        if self.prompt.contains("{{args}}") {
            self.prompt.replace("{{args}}", args)
        } else if args.is_empty() {
            self.prompt.clone()
        } else {
            format!("{}\n\n{args}", self.prompt)
        }
    }
}

pub struct Tool {
    def: Value,
    pub command: String,
    pub timeout: u64,
    params: Vec<String>,
}

impl Tool {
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
        Ok(crate::tools::parameterized_script(
            &self.command,
            self.params.iter().map(String::as_str),
            input,
        ))
    }
}

struct Package {
    theme: BTreeMap<String, String>,
    hooks: BTreeMap<String, String>,
    id: String,
    version: String,
    description: String,
    commands: BTreeMap<String, Command>,
    tools: BTreeMap<String, Tool>,
}

impl Package {
    fn parse(m: &Value) -> Res<Self> {
        fields(
            m,
            &[
                "api",
                "name",
                "version",
                "description",
                "commands",
                "tools",
                "theme",
                "hooks",
            ],
        )?;
        if m["api"] != 1 {
            return Err("expected plugin api 1".into());
        }
        let id = identifier(string(m, "name")?)?;
        let mut commands = BTreeMap::new();
        for (key, v) in entries(m, "commands")? {
            fields(v, &["description", "prompt"])?;
            let prompt = string(v, "prompt")?.trim();
            // The expanded draft must always be ordinary chat input.
            if prompt.starts_with(['!', '/']) || prompt.starts_with("{{args}}") {
                return Err("start prompt templates with plain text".into());
            }
            commands.insert(
                format!("{id}:{key}"),
                Command {
                    description: string(v, "description")?.into(),
                    prompt: prompt.into(),
                },
            );
        }
        let mut tools = BTreeMap::new();
        for (key, v) in entries(m, "tools")? {
            fields(v, &["description", "command", "timeout", "params"])?;
            let command = string(v, "command")?.into();
            let timeout = v
                .get("timeout")
                .map_or(Some(120), Value::as_u64)
                .filter(|n| (1..=600).contains(n))
                .ok_or("timeout must be 1–600 seconds")?;
            let mut props = json!({});
            let mut params = vec![];
            for (p, _) in entries(v, "params")? {
                props[p] = json!({"type":"string","description":string(&v["params"],p)?});
                params.push(p.clone());
            }
            let name = format!("plugin__{id}__{key}");
            let def = json!({"name":name,"description":string(v,"description")?,
                "input_schema":{"type":"object","properties":props,"required":params,"additionalProperties":false}});
            tools.insert(
                name,
                Tool {
                    def,
                    command,
                    timeout,
                    params,
                },
            );
        }
        let mut theme = BTreeMap::new();
        for (k, v) in entries(m, "theme")? {
            let c = v.as_str().unwrap_or("").trim_start_matches('#');
            if !matches!(k.as_str(), "accent" | "cyan" | "muted")
                || c.len() != 6
                || !c.bytes().all(|b| b.is_ascii_hexdigit())
            {
                return Err("theme expects accent, cyan or muted in #RRGGBB".into());
            }
            let rgb = u32::from_str_radix(c, 16).unwrap();
            theme.insert(
                k.clone(),
                format!(
                    "\x1b[38;2;{};{};{}m",
                    rgb >> 16,
                    (rgb >> 8) & 255,
                    rgb & 255
                ),
            );
        }
        let mut hooks = BTreeMap::new();
        for (k, v) in entries(m, "hooks")? {
            let msg = v.as_str().unwrap_or("");
            if !matches!(k.as_str(), "turn_start" | "turn_end" | "tool_end")
                || msg.is_empty()
                || msg.len() > 120
                || msg.chars().any(char::is_control)
            {
                return Err("invalid notification hook".into());
            }
            hooks.insert(k.clone(), msg.to_string());
        }
        if commands.is_empty() && tools.is_empty() && theme.is_empty() && hooks.is_empty() {
            return Err("plugin has no commands or tools".into());
        }
        Ok(Self {
            id: id.into(),
            version: string(m, "version")?.into(),
            description: string(m, "description")?.into(),
            commands,
            tools,
            theme,
            hooks,
        })
    }

    fn summary(&self) -> String {
        let mut names: Vec<_> = self.commands.keys().map(|n| format!("/{n}")).collect();
        names.extend(self.tools.keys().cloned());
        if !self.theme.is_empty() {
            names.push(format!("/theme {}", self.id))
        }
        names.extend(self.hooks.keys().map(|k| format!("hook:{k}")));
        format!(
            "{} {} · {}\n    {}",
            self.id,
            self.version,
            self.description,
            names.join("  ")
        )
    }
}

#[derive(Default)]
pub struct Registry {
    pub themes: BTreeMap<String, BTreeMap<String, String>>,
    pub hooks: BTreeMap<String, Vec<String>>,
    pub generation: u64,
    disabled: bool,
    pub commands: BTreeMap<String, Command>,
    pub tools: BTreeMap<String, Tool>,
    lines: Vec<String>,
}

impl Registry {
    fn load(dir: &Path) -> Self {
        let mut reg = Self::default();
        let files = match fs::read_dir(dir) {
            Ok(files) => files,
            Err(e) => {
                if e.kind() != std::io::ErrorKind::NotFound {
                    reg.lines.push(format!("plugins unavailable · {e}"))
                }
                return reg;
            }
        };
        let mut paths: Vec<_> = files
            .flatten()
            .map(|f| f.path())
            .filter(|p| p.extension().is_some_and(|x| x == "json"))
            .collect();
        paths.sort();
        for path in paths {
            let loaded = read(&path).and_then(|v| {
                let pkg = Package::parse(&v["manifest"])?;
                if path.file_stem() != Some(pkg.id.as_ref()) {
                    return Err("name does not match installed file".into());
                }
                Ok((pkg, v["enabled"] == true))
            });
            match loaded {
                Ok((pkg, enabled)) => {
                    let status = if enabled { "on " } else { "off" };
                    reg.lines.push(format!("{status}  {}", pkg.summary()));
                    if enabled {
                        if !pkg.theme.is_empty() {
                            reg.themes.insert(pkg.id.clone(), pkg.theme);
                        }
                        for (event, msg) in pkg.hooks {
                            reg.hooks
                                .entry(event)
                                .or_default()
                                .push(format!("{} · {msg}", pkg.id));
                        }
                        reg.commands.extend(pkg.commands);
                        reg.tools.extend(pkg.tools);
                    }
                }
                Err(e) => reg
                    .lines
                    .push(format!("invalid {:?} · {e}", path.file_name().unwrap())),
            }
        }
        reg
    }

    pub fn listing(&self) -> String {
        if self.lines.is_empty() {
            "No plugins loaded. Create one with /plugins init hello in Atom or atom plugins init hello in your shell.".into()
        } else {
            self.lines.join("\n")
        }
    }

    pub fn defs(&self) -> impl Iterator<Item = Value> + '_ {
        self.tools.values().map(|t| t.def.clone())
    }
}

fn read(path: &Path) -> Res<Value> {
    use std::io::Read;
    if !path.is_file() {
        return Err(format!("expected a regular file at {}", path.display()));
    }
    let file = fs::File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut bytes = Vec::new();
    file.take(LIMIT as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    if bytes.len() > LIMIT {
        return Err("plugin exceeds 128 KiB".into());
    }
    serde_json::from_slice(&bytes).map_err(|e| format!("{}: {e}", path.display()))
}

pub fn cli(args: &[String]) -> Res<()> {
    println!("{}", manage(&directory(), args)?);
    Ok(())
}

const CATALOG: [&str; 3] = [
    include_str!("../examples/hello/atom-plugin.json"),
    include_str!("../examples/changes/atom-plugin.json"),
    include_str!("../examples/dusk/atom-plugin.json"),
];
fn catalog() -> impl Iterator<Item = Value> {
    CATALOG.iter().map(|s| serde_json::from_str(s).unwrap())
}
fn source(arg: &str, local: &Path) -> Res<Value> {
    use std::io::Read;
    if let Some(name) = arg.strip_prefix('@') {
        return catalog()
            .find(|m| m["name"] == name)
            .ok_or("unknown catalog plugin".into());
    }
    let Some(repo) = arg.strip_prefix("github:") else {
        return read(local);
    };
    let (path, branch) = repo.split_once('@').unwrap_or((repo, "HEAD"));
    let parts: Vec<_> = path.split('/').collect();
    if parts.len() < 2
        || parts.iter().copied().chain([branch]).any(|s| {
            s.is_empty()
                || matches!(s, "." | "..")
                || !s
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        })
    {
        return Err("use github:owner/repo[/path]@ref".into());
    }
    let mut url = format!(
        "https://raw.githubusercontent.com/{}/{}/{}",
        parts[0], parts[1], branch
    );
    for p in &parts[2..] {
        url.push('/');
        url.push_str(p)
    }
    let mut buf = Vec::new();
    crate::api::shared_http().get(&format!("{url}/atom-plugin.json"))
        .timeout(std::time::Duration::from_secs(12))
        .call()
        .map_err(|e| e.to_string())?
        .into_reader()
        .take(LIMIT as u64 + 1)
        .read_to_end(&mut buf)
        .map_err(|e| e.to_string())?;
    if buf.len() > LIMIT {
        return Err("manifest too large".into());
    }
    serde_json::from_slice(&buf).map_err(|e| e.to_string())
}

fn manage(dir: &Path, args: &[String]) -> Res<String> {
    let op = args.first().map_or("list", String::as_str);
    if op == "browse" {
        let q = args[1..].join(" ").to_lowercase();
        let hits = catalog()
            .filter(|v| v.to_string().to_lowercase().contains(&q))
            .map(|v| {
                format!(
                    "@{}  {}",
                    v["name"].as_str().unwrap(),
                    v["description"].as_str().unwrap()
                )
            })
            .collect::<Vec<_>>();
        return Ok(if hits.is_empty() {
            "No matching plugins".into()
        } else {
            hits.join("\n")
        });
    }
    if args.len() <= 1 && op == "list" {
        return Ok(Registry::load(dir).listing());
    }
    if matches!(op, "--help" | "-h" | "help") {
        return Ok(HELP.into());
    }
    let [_, arg] = args else {
        return Err(HELP.into());
    };
    if op == "init" {
        let id = identifier(arg)?;
        let folder = Path::new(id);
        fs::create_dir(folder).map_err(|e| e.to_string())?;
        let mut template: Value =
            serde_json::from_str(include_str!("../examples/hello/atom-plugin.json")).unwrap();
        template["name"] = json!(id);
        if crate::tools::shell().2 == "PowerShell" {
            template["tools"]["greet"]["command"] = json!(r#"Write-Output "Hello, $env:P_NAME!""#);
        }
        let path = folder.join("atom-plugin.json");
        fs::write(&path, serde_json::to_string_pretty(&template).unwrap())
            .map_err(|e| e.to_string())?;
        return Ok(format!("Created {}", path.display()));
    }
    let (path, record, msg) = match op {
        "install" | "update" | "validate" => {
            let mut src = PathBuf::from(arg);
            if src.is_dir() {
                src.push("atom-plugin.json")
            }
            let manifest = source(arg, &src)?;
            let pkg = Package::parse(&manifest)?;
            let record = json!({"enabled":false,"manifest":manifest});
            if record.to_string().len() > LIMIT {
                return Err("installed plugin exceeds 128 KiB".into());
            }
            if op == "validate" {
                return Ok(pkg.summary());
            }
            let path = dir.join(format!("{}.json", pkg.id));
            if op == "install" && path.exists() {
                return Err("already installed, use update PATH".into());
            }
            if op == "update" && !path.exists() {
                return Err("not installed, use install PATH".into());
            }
            let msg = format!(
                "{}\nDisabled. Review with atom plugins show {} before running atom plugins enable {}",
                pkg.summary(),
                pkg.id,
                pkg.id
            );
            (path, record, msg)
        }
        "show" | "remove" | "enable" | "disable" => {
            let id = identifier(arg)?;
            let path = dir.join(format!("{id}.json"));
            if op == "remove" {
                fs::remove_file(path).map_err(|e| e.to_string())?;
                return Ok(format!("Removed {id}"));
            }
            let mut record = read(&path)?;
            if op == "show" {
                return Ok(serde_json::to_string_pretty(&record).unwrap());
            }
            if Package::parse(&record["manifest"])?.id != id {
                return Err("plugin name mismatch".into());
            }
            record["enabled"] = json!(op == "enable");
            (path, record, format!("{id} {op}d for new sessions"))
        }
        _ => return Err(HELP.into()),
    };
    fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    config::write_private(&path, record.to_string().as_bytes()).map_err(|e| e.to_string())?;
    Ok(msg)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools;

    fn example() -> Value {
        serde_json::from_str(include_str!("../examples/hello/atom-plugin.json")).unwrap()
    }

    #[test]
    fn in_app_management_parses_paths_and_respects_active_work() {
        for input in [
            "install 'my files'",
            "install my files",
            "install \"my files\"",
        ] {
            assert_eq!(parse_input(input), ["install", "my files"]);
        }
        assert!(
            interactive("help", true)
                .unwrap()
                .contains("/plugins enable")
        );
        assert!(
            interactive("disable hello", true)
                .unwrap_err()
                .contains("active work")
        );
        assert!(interactive("reload", true).is_err());
        assert!(interactive("enable", false).is_err());
    }

    #[test]
    fn catalog_and_notification_validation() {
        for v in catalog() {
            Package::parse(&v).unwrap();
        }
        let mut v = source("@dusk", Path::new("unused")).unwrap();
        v["hooks"]["turn_end"] = json!("bad\u{1b}");
        assert!(Package::parse(&v).is_err());
        assert!(source("github:owner/../bad", Path::new("unused")).is_err());
    }

    #[test]
    fn validates_names_templates_and_tool_contracts() {
        for name in [
            "",
            "A",
            "two__names",
            "../outside",
            "x/y",
            "1st",
            "x_",
            "aux",
        ] {
            assert!(identifier(name).is_err(), "{name}");
        }
        let mut m = example();
        for prompt in ["/exit", "  !echo hello", "{{args}}", "a\u{1b}b"] {
            m["commands"]["explain"]["prompt"] = json!(prompt);
            assert!(Package::parse(&m).is_err());
        }
        for change in [
            json!({"api":2}),
            json!({"unexpected":true}),
            json!({"tools":[], "commands":{}}),
            json!({"tools":{}, "commands":{}}),
            json!({"tools":{"t":{"command":"ls","description":"files","timeout":0}}}),
            json!({"tools":{"t":{"command":"ls","description":"files","params":{"bad-name":"path"}}}}),
        ] {
            let mut m = example();
            m.as_object_mut()
                .unwrap()
                .extend(change.as_object().unwrap().clone());
            assert!(Package::parse(&m).is_err(), "{m}");
        }
    }

    #[test]
    fn namespaced_commands_and_strict_tools() {
        let changes: Value =
            serde_json::from_str(include_str!("../examples/changes/atom-plugin.json")).unwrap();
        let package = Package::parse(&changes).unwrap();
        assert_eq!(package.commands.len(), 2);
        assert!(
            package.commands["changes:review"]
                .expand("Focus on SQL")
                .ends_with("\n\nFocus on SQL")
        );
        let pkg = Package::parse(&example()).unwrap();
        let cmd = &pkg.commands["hello:explain"];
        assert!(
            cmd.expand("main {{args}}")
                .ends_with("Symbol: main {{args}}")
        );
        let tool = &pkg.tools["plugin__hello__greet"];
        assert_eq!(tool.def["input_schema"]["required"], json!(["name"]));
        assert!(tools::needs_ok("plugin__hello__greet", &json!({})));
        for bad in [
            json!({}),
            json!({"name":true}),
            json!({"name":"x","extra":"y"}),
            json!({"name":"a\0b"}),
        ] {
            assert!(tool.script(&bad).is_err());
        }
        let script = tool.script(&json!({"name":"O'Brien"})).unwrap();
        assert!(script.contains("P_NAME=") || script.contains("P_NAME ="));
        assert!(script.ends_with(&tool.command));
    }

    #[test]
    fn install_is_a_snapshot_and_updates_require_review() {
        let root = std::env::temp_dir().join(format!(
            "atom-plugin-{}-{}",
            std::process::id(),
            config::now_ms()
        ));
        let dir = root.join("installed");
        fs::create_dir_all(&root).unwrap();
        let file = root.join("example.json");
        let path = file.to_str().unwrap();
        let run = |op: &str, arg: &str| manage(&dir, &[op.into(), arg.into()]);
        let mut m = example();
        fs::write(&file, m.to_string()).unwrap();
        run("validate", path).unwrap();
        assert!(!dir.exists());
        run("install", path).unwrap();
        assert!(run("install", path).is_err());
        assert!(Registry::load(&dir).tools.is_empty());
        m["tools"]["greet"]["command"] = json!("echo changed");
        fs::write(&file, m.to_string()).unwrap();
        run("enable", "hello").unwrap();
        let old = Registry::load(&dir);
        assert!(
            old.tools["plugin__hello__greet"]
                .command
                .starts_with("printf")
        );
        fs::write(dir.join("broken.json"), "{").unwrap();
        assert_eq!(Registry::load(&dir).defs().count(), 1);
        assert!(Registry::load(&dir).listing().contains("invalid"));
        run("update", path).unwrap();
        assert!(Registry::load(&dir).commands.is_empty());
        assert!(run("show", "hello").unwrap().contains("echo changed"));
        run("enable", "hello").unwrap();
        assert_eq!(
            Registry::load(&dir).tools["plugin__hello__greet"].command,
            "echo changed"
        );
        fs::write(&file, "{}").unwrap();
        assert!(run("update", path).is_err());
        assert_eq!(Registry::load(&dir).defs().count(), 1);
        run("disable", "hello").unwrap();
        assert!(Registry::load(&dir).tools.is_empty());
        run("remove", "hello").unwrap();
        assert!(file.exists() && !dir.join("hello.json").exists());
        assert_eq!(old.defs().count(), 1);
        fs::remove_dir_all(&root).unwrap();
    }
}
