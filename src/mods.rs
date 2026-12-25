//! Mods change how atom looks, talks and works: commands, tools, themes, hooks, keys, the
//! interface, instructions, skills and default settings, all from one JSON file.
//! A session works with a snapshot. Only explicit, idle actions refresh it, so editing a
//! file cannot swap a command after approval.
mod hooks;
mod manifest;

pub use hooks::{after_tool, before_tool, in_background, watch};
#[cfg(test)]
pub use manifest::COLORS;
pub use manifest::{Action, Command, Hook, Look, Rgb, Skill, Status, Theme, Tool, expand};

use crate::{Res, config, settings};
use manifest::{Package, identifier};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    sync::{Arc, OnceLock, RwLock},
};

const HELP: &str = "atom mods
  browse [QUERY]        find bundled mods · install @name or github:owner/repo[/path]@ref
  list                  show installed mods
  init NAME             create NAME/atom-mod.json
  validate PATH         check a directory or JSON manifest
  install PATH          copy a mod into your config, disabled
  update PATH           replace an installed mod and disable it for review
  show NAME             inspect the installed manifest
  enable NAME           trust and activate a mod for future sessions
  disable NAME          deactivate a mod for future sessions
  remove NAME           delete the installed copy";

const LIMIT: usize = 128 * 1024;
/// The manifest's file name, and the one from when mods were called plugins.
const MANIFESTS: [&str; 2] = ["atom-mod.json", "atom-plugin.json"];
static SESSION: OnceLock<RwLock<Arc<Registry>>> = OnceLock::new();

pub fn session() -> Arc<Registry> {
    SESSION.get_or_init(RwLock::default).read().unwrap().clone()
}

/// Loads the enabled mods for this process and gives `cfg` the settings they bring, where the
/// user has none of their own.
pub fn start(cfg: &mut config::Config, disabled: bool) {
    let registry = if disabled || !settings::on(&cfg.raw, "mods") {
        Registry {
            disabled: true,
            lines: vec!["Mods are off for this session (--no-mods or the mods setting)".into()],
            ..Registry::default()
        }
    } else {
        Registry::load(&directory())
    };
    for (key, val) in &registry.settings {
        if cfg.raw[key].is_null() {
            cfg.set(key, val);
        }
    }
    SESSION
        .set(RwLock::new(Arc::new(registry)))
        .unwrap_or_else(|_| panic!("mod registry already initialized"));
}

pub const ACTIONS: &[(&str, &str, bool)] = &[
    ("browse", "search bundled mods", false),
    ("list", "show installed mods", false),
    ("init", "create a starter folder · NAME", true),
    ("validate", "check a manifest · PATH", true),
    ("install", "install a disabled copy · PATH", true),
    ("show", "inspect a manifest · NAME", true),
    ("enable", "trust and load a mod · NAME", true),
    ("disable", "unload a mod · NAME", true),
    ("update", "replace and disable for review · PATH", true),
    ("remove", "delete the installed copy · NAME", true),
    ("reload", "refresh mods from disk", false),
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
            "{}\n/mods help · /mods reload",
            session().listing()
        ));
    }
    if matches!(op, "help" | "-h" | "--help") {
        return Ok(ACTIONS
            .iter()
            .map(|(name, desc, _)| format!("/mods {name:<9} {desc}"))
            .collect::<Vec<_>>()
            .join("\n"));
    }
    let refresh = matches!(
        op,
        "reload" | "install" | "enable" | "disable" | "update" | "remove"
    );
    if refresh && session().disabled {
        return Err("Mods are off. Restart without --no-mods, or use /settings mods on, to manage them.".into());
    }
    if busy && (refresh || op == "init") {
        return Err("Wait for active work to finish before changing mods.".into());
    }
    let dir = directory();
    let output = if op == "reload" && args.len() == 1 {
        "Reloaded mods".to_string()
    } else {
        manage(&dir, &args).map_err(|e| {
            if e == HELP {
                "Usage: /mods help".into()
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
    Ok(match op {
        "enable" | "disable" => format!("{} {op}d · /mods lists what is on", args[1]),
        "install" | "update" => output.replace("atom mods ", "/mods "),
        "reload" => format!("{output}\n{listing}"),
        _ => output,
    })
}

/// Where installed mods are kept. The folder from when they were called plugins moves along.
fn directory() -> PathBuf {
    let (dir, old) = (config::config_dir().join("mods"), config::config_dir().join("plugins"));
    if !dir.exists() && old.is_dir() && fs::rename(&old, &dir).is_err() {
        return old;
    }
    dir
}

/// Old sessions may still name a tool plugin__….
pub fn is_tool(name: &str) -> bool {
    name.starts_with("mod__") || name.starts_with("plugin__")
}

#[derive(Default)]
pub struct Registry {
    pub generation: u64,
    disabled: bool,
    pub commands: BTreeMap<String, Command>,
    tools: BTreeMap<String, Tool>,
    pub themes: BTreeMap<String, Theme>,
    pub hooks: BTreeMap<String, Vec<Hook>>,
    pub keys: BTreeMap<String, String>,
    /// How the interface looks: for each part, the last mod that has one.
    pub look: Look,
    /// Header and footer templates and status commands, with the mod they come from.
    pub headers: Vec<(String, String)>,
    pub footer: Option<(String, String)>,
    pub statuses: Vec<(String, Status)>,
    pub instructions: Vec<(String, String)>,
    /// With the mod each comes from.
    pub skills: BTreeMap<String, (String, Skill)>,
    pub settings: BTreeMap<String, Value>,
    lines: Vec<String>,
}

impl Registry {
    fn load(dir: &Path) -> Self {
        let mut reg = Self::default();
        let files = match fs::read_dir(dir) {
            Ok(files) => files,
            Err(e) => {
                if e.kind() != std::io::ErrorKind::NotFound {
                    reg.lines.push(format!("mods unavailable · {e}"))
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
                        reg.add(pkg);
                    }
                }
                Err(e) => reg
                    .lines
                    .push(format!("invalid {:?} · {e}", path.file_name().unwrap())),
            }
        }
        reg
    }

    fn add(&mut self, pkg: Package) {
        let id = pkg.id;
        self.commands.extend(pkg.commands);
        self.tools.extend(pkg.tools);
        self.themes.extend(pkg.themes);
        for (event, list) in pkg.hooks {
            self.hooks.entry(event).or_default().extend(list);
        }
        for (key, does) in pkg.keys {
            if self.keys.insert(key.clone(), does).is_some() {
                self.lines.push(format!("     {id} takes over the key {key} from another mod"));
            }
        }
        let (look, new) = (&mut self.look, pkg.look);
        for (old, new) in [
            (&mut look.brand, new.brand),
            (&mut look.mark, new.mark),
            (&mut look.prompt, new.prompt),
            (&mut look.placeholder, new.placeholder),
            (&mut look.thinking, new.thinking),
        ] {
            if new.is_some() {
                *old = new;
            }
        }
        if !new.spinner.is_empty() {
            look.spinner = new.spinner;
        }
        self.headers.extend(new.header.map(|t| (id.clone(), t)));
        if let Some(t) = new.footer {
            self.footer = Some((id.clone(), t));
        }
        self.statuses.extend(new.status.map(|s| (id.clone(), s)));
        self.instructions.extend(pkg.instructions.map(|t| (id.clone(), t)));
        self.skills.extend(pkg.skills.into_iter().map(|(name, s)| (name, (id.clone(), s))));
        self.settings.extend(pkg.settings);
    }

    pub fn listing(&self) -> String {
        if self.lines.is_empty() {
            "No mods loaded. Create one with /mods init hello in Atom or atom mods init hello in your shell, or ask Atom to make one for you.".into()
        } else {
            self.lines.join("\n")
        }
    }

    pub fn defs(&self) -> impl Iterator<Item = Value> + '_ {
        self.tools.values().map(|t| t.def.clone())
    }

    pub fn tool(&self, name: &str) -> Option<&Tool> {
        self.tools.get(name).or_else(|| self.tools.get(&name.replacen("plugin__", "mod__", 1)))
    }

    /// A command by its full name, or by the part after the colon when only one mod has it.
    pub fn command(&self, name: &str) -> Option<&Command> {
        self.commands.get(name).or_else(|| {
            let mut same = self.commands.iter().filter(|(k, _)| k.split_once(':').is_some_and(|(_, short)| short == name));
            same.next().filter(|_| same.next().is_none()).map(|(_, c)| c)
        })
    }

    /// The instructions of all mods, for the system prompt.
    pub fn prompt_section(&self) -> String {
        self.instructions
            .iter()
            .map(|(id, text)| format!("\n\n# Instructions from the user's mod {id}\n{}", text.trim()))
            .collect()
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
        return Err("mod exceeds 128 KiB".into());
    }
    serde_json::from_slice(&bytes).map_err(|e| format!("{}: {e}", path.display()))
}

pub fn cli(args: &[String]) -> Res<()> {
    println!("{}", manage(&directory(), args)?);
    Ok(())
}

const CATALOG: [&str; 6] = [
    include_str!("../examples/hello/atom-mod.json"),
    include_str!("../examples/changes/atom-mod.json"),
    include_str!("../examples/dusk/atom-mod.json"),
    include_str!("../examples/aurora/atom-mod.json"),
    include_str!("../examples/gitline/atom-mod.json"),
    include_str!("../examples/guard/atom-mod.json"),
];
fn catalog() -> impl Iterator<Item = Value> {
    CATALOG.iter().map(|s| serde_json::from_str(s).unwrap())
}
fn source(arg: &str, local: &Path) -> Res<Value> {
    use std::io::Read;
    if let Some(name) = arg.strip_prefix('@') {
        return catalog()
            .find(|m| m["name"] == name)
            .ok_or("unknown bundled mod".into());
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
    let get = |name: &str| -> Res<Vec<u8>> {
        let mut buf = Vec::new();
        crate::api::shared_http()
            .get(&format!("{url}/{name}"))
            .timeout(std::time::Duration::from_secs(12))
            .call()
            .map_err(|e| format!("{name}: {e}"))?
            .into_reader()
            .take(LIMIT as u64 + 1)
            .read_to_end(&mut buf)
            .map_err(|e| e.to_string())?;
        Ok(buf)
    };
    let buf = get(MANIFESTS[0]).or_else(|e| get(MANIFESTS[1]).map_err(|_| e))?;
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
            "No matching mods".into()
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
            serde_json::from_str(include_str!("../examples/hello/atom-mod.json")).unwrap();
        template["name"] = json!(id);
        if crate::tools::shell().2 == "PowerShell" {
            template["tools"]["greet"]["command"] = json!(r#"Write-Output "Hello, $env:P_NAME!""#);
        }
        let path = folder.join(MANIFESTS[0]);
        fs::write(&path, serde_json::to_string_pretty(&template).unwrap())
            .map_err(|e| e.to_string())?;
        return Ok(format!("Created {}", path.display()));
    }
    let (path, record, msg) = match op {
        "install" | "update" | "validate" => {
            let mut src = PathBuf::from(arg);
            if src.is_dir() {
                let folder = src;
                src = MANIFESTS.map(|m| folder.join(m)).into_iter().find(|p| p.is_file()).unwrap_or_else(|| folder.join(MANIFESTS[0]));
            }
            let manifest = source(arg, &src)?;
            let pkg = Package::parse(&manifest)?;
            let record = json!({"enabled":false,"manifest":manifest});
            if record.to_string().len() > LIMIT {
                return Err("installed mod exceeds 128 KiB".into());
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
                "{}\nDisabled. Review with atom mods show {} before running atom mods enable {}",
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
                return Err("mod name mismatch".into());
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
    
    fn example() -> Value {
        serde_json::from_str(include_str!("../examples/hello/atom-mod.json")).unwrap()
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
                .contains("/mods enable")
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
    fn bundled_mods_are_valid() {
        for v in catalog() {
            Package::parse(&v).unwrap();
        }
        assert!(source("@dusk", Path::new("unused")).is_ok() && source("@nope", Path::new("unused")).is_err());
        assert!(source("github:owner/../bad", Path::new("unused")).is_err());
    }

    #[test]
    fn install_is_a_snapshot_and_updates_require_review() {
        let root = std::env::temp_dir().join(format!(
            "atom-mods-{}-{}",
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
            old.tools["mod__hello__greet"]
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
            Registry::load(&dir).tool("plugin__hello__greet").unwrap().command,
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

    #[test]
    fn mods_join_and_the_last_one_wins() {
        let mut reg = Registry::default();
        for m in [
            json!({"api":1,"name":"a","version":"1","description":"d","ui":{"brand":"one","mark":"a","header":"{model}"},
                "commands":{"go":{"description":"d","prompt":"go"},"only":{"description":"d","prompt":"only"}},"keys":{"f6":"/a:go"},
                "instructions":"Be brief."}),
            json!({"api":1,"name":"b","version":"1","description":"d","ui":{"brand":"two","status":{"run":"date"}},
                "commands":{"go":{"description":"d","prompt":"go"}},"keys":{"F6":"/b:go"},"settings":{"effort":"low"}}),
        ] {
            reg.add(Package::parse(&m).unwrap());
        }
        assert_eq!((reg.look.brand.as_deref(), reg.look.mark.as_deref()), (Some("two"), Some("a")));
        assert_eq!(reg.headers.len(), 2);
        assert_eq!(reg.keys["f6"], "/b:go");
        assert!(reg.listing().contains("takes over the key f6"));
        assert!(reg.command("only").is_some() && reg.command("go").is_none() && reg.command("b:go").is_some());
        assert!(reg.prompt_section().ends_with("mod a\nBe brief."));
    }
}
