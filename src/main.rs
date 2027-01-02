mod agent;
mod api;
mod app;
mod http;
mod cluster;
mod skills;
mod speech;
mod config;
mod interop;
mod lsp;
mod mcp;
mod media;
mod models;
mod mods;
mod net;
mod race;
mod background;
mod providers;
mod repomap;
mod settings;
mod swarm;
mod team;
mod tools;
mod tui;
mod update;

use std::time::Duration;

pub type Res<T> = Result<T, String>;

const HELP: &str = "atom - tiny terminal coding agent

usage: atom [options]        interactive session
       atom login            pick a provider: Claude Code, Google Antigravity, API keys, local servers
       atom models           list models across all configured and discovered providers
       atom mcp              connect the configured MCP servers and list their tools
       atom selftest         visibly benchmark fake model tool calls (1–100,000 TPS)
       atom serve [--addr IP[:PORT]] [--read-only]  let a paired machine or the Atom apps use this one (Tailscale address by default)
       atom serve --local [--port N]  serve the desktop app on this computer (loopback only)
       atom pair ADDRESS CODE  pair with a machine running atom serve
       atom unpair NAME      forget a paired machine or device: it can't connect here any more
       atom background NAME     start a detached Atom session
       atom attach NAME         reconnect to a running session
       atom background list     list detached and attached sessions
       atom race --auto BENCHMARK TASK   compare two auto-approved worktrees
       atom mods [list|browse|init|validate|install|show|enable|disable|update|remove] [NAME|PATH]
       atom skills [add NAME|OWNER/REPO[/PATH]|--suggested | remove NAME | search WORDS]  skills: list, install, browse
       atom update           install the latest GitHub release over this binary

options:
  -c, --continue          resume the last session in this directory
  -r, --resume [ID]       pick a saved session, or resume session ID directly
  -m, --model NAME        override the model (supports provider:model and aliases)
      --effort LEVEL      reasoning effort: low, medium, high, xhigh, max, default
      --wire PROTOCOL     OpenAI wire protocol: auto, responses, completions
      --sandbox           run shell commands in an OS sandbox (bwrap / sandbox-exec)
      --code-mode         tool calls go through one python tool (atom.* API); only python (by default you get both)
      --no-mods           ignore installed mods for this session
      --no-lsp            disable built-in LSP diagnostics and symbol server
      --slim              force the slim context diet (always prune; default is cache-aware auto)
  -p, --print TEXT        run one prompt non-interactively (auto-approves tools; pipes stdin)
      --json              emit structured JSON output with -p/--print
      --yolo              auto-approve tool calls
  -h, --help              this help
  -V, --version           print version";

#[derive(Debug, PartialEq)]
enum Action {
    Login,
    Models,
    Mcp,
    Selftest,
    Serve(Option<String>, bool),
    ServeLocal(u16),
    Pair(String, String),
    Unpair(String),
    Skills(Vec<String>),
    Update,
    Mods(Vec<String>),
    Help,
    Version,
    Run(RunOpts),
}

#[derive(Debug, Default, PartialEq)]
struct RunOpts {
    resume: bool,
    pick: bool,
    resume_id: Option<String>,
    model: Option<String>,
    effort: Option<String>,
    wire: Option<String>,
    sandbox: bool,
    no_lsp: bool,
    no_mods: bool,
    code_mode: bool,
    slim: bool,
    prompt: Option<String>,
    json: bool,
    yolo: bool,
}

fn split_flag(arg: &str) -> (&str, Option<&str>) {
    if arg.starts_with("--") || (arg.starts_with('-') && arg.len() > 2 && arg.as_bytes()[2] == b'=') {
        match arg.split_once('=') {
            Some((k, v)) => (k, Some(v)),
            None => (arg, None),
        }
    } else {
        (arg, None)
    }
}

fn take_val(flag: &str, inline: Option<&str>, args: &mut std::iter::Peekable<impl Iterator<Item = String>>, allow_empty: bool) -> Result<String, String> {
    let val = match inline {
        Some(v) => v.to_string(),
        None => args.next().ok_or_else(|| format!("missing value for {flag}"))?,
    };
    if !allow_empty && val.trim().is_empty() {
        return Err(format!("missing value for {flag}"));
    }
    Ok(val)
}

fn parse_args(iter: impl IntoIterator<Item = String>) -> Result<Action, String> {
    let mut args = iter.into_iter().peekable();
    let mut opts = RunOpts::default();
    let mut saw_flag = false;

    while let Some(raw) = args.next() {
        if !saw_flag {
            match raw.as_str() {
                "login" => {
                    if let Some(extra) = args.next() {
                        return Err(format!("unknown argument for login: {extra}"));
                    }
                    return Ok(Action::Login);
                }
                "models" => {
                    if let Some(extra) = args.next() {
                        return Err(format!("unknown argument for models: {extra}"));
                    }
                    return Ok(Action::Models);
                }
                "mcp" => {
                    if let Some(extra) = args.next() {
                        return Err(format!("unknown argument for mcp: {extra}"));
                    }
                    return Ok(Action::Mcp);
                }
                "selftest" => {
                    if let Some(extra) = args.next() {
                        return Err(format!("unknown argument for selftest: {extra}"));
                    }
                    return Ok(Action::Selftest);
                }
                "mods" | "plugins" => return Ok(Action::Mods(args.collect())),
                "skills" => return Ok(Action::Skills(args.collect())),
                "update" => {
                    if let Some(extra) = args.next() {
                        return Err(format!("unknown argument for update: {extra}"));
                    }
                    return Ok(Action::Update);
                }
                "serve" => {
                    let (mut addr, mut local, mut read_only, mut port) = (None, false, false, 0u16);
                    while let Some(a) = args.next() {
                        let (k, inline) = split_flag(&a);
                        match k {
                            "--addr" => addr = Some(take_val("--addr", inline, &mut args, false)?),
                            "--local" => local = true,
                            "--read-only" => read_only = true,
                            "--port" => port = take_val("--port", inline, &mut args, false)?.parse().map_err(|_| "bad --port".to_string())?,
                            "-h" | "--help" => return Ok(Action::Help),
                            _ => return Err(format!("unknown argument: {a}")),
                        }
                    }
                    if local {
                        if addr.is_some() {
                            return Err("--local listens on 127.0.0.1 only; drop --addr".into());
                        }
                        if read_only {
                            return Err("--read-only is for paired machines; the desktop app needs full access".into());
                        }
                        return Ok(Action::ServeLocal(port));
                    }
                    return Ok(Action::Serve(addr, read_only));
                }
                "unpair" => {
                    let name = args.next().ok_or_else(|| "usage: atom unpair <name>".to_string())?;
                    if let Some(extra) = args.next() {
                        return Err(format!("unknown argument for unpair: {extra}"));
                    }
                    return Ok(Action::Unpair(name));
                }
                "pair" => {
                    let addr = args.next().ok_or_else(|| "usage: atom pair <address> <code>".to_string())?;
                    let code = args.next().ok_or_else(|| "usage: atom pair <address> <code>".to_string())?;
                    if let Some(extra) = args.next() {
                        return Err(format!("unknown argument for pair: {extra}"));
                    }
                    return Ok(Action::Pair(addr, code));
                }
                _ => {}
            }
        }
        saw_flag = true;
        let (flag, inline) = split_flag(&raw);
        match flag {
            "-c" | "--continue" => {
                if inline.is_some() {
                    return Err(format!("{flag} does not take a value"));
                }
                opts.resume = true;
            }
            "-r" | "--resume" => {
                if let Some(v) = inline {
                    if v.trim().is_empty() {
                        return Err(format!("missing value for {flag}"));
                    }
                    opts.resume_id = Some(v.to_string());
                    opts.pick = false;
                } else if args.peek().is_some_and(|next| !next.starts_with('-')) {
                    opts.resume_id = args.next();
                    opts.pick = false;
                } else {
                    opts.pick = true;
                }
            }
            "-m" | "--model" => opts.model = Some(take_val(flag, inline, &mut args, false)?),
            "--effort" => {
                let e = take_val(flag, inline, &mut args, false)?;
                if !matches!(e.as_str(), "low" | "medium" | "high" | "xhigh" | "max" | "default") {
                    return Err(format!("invalid --effort `{e}`: use low, medium, high, xhigh, max, or default"));
                }
                opts.effort = Some(e);
            }
            "--wire" => {
                let w = take_val(flag, inline, &mut args, false)?;
                if !matches!(w.as_str(), "auto" | "responses" | "completions") {
                    return Err(format!("invalid --wire `{w}`: use auto, responses, or completions"));
                }
                opts.wire = Some(w);
            }
            "--sandbox" => {
                if inline.is_some() {
                    return Err("--sandbox does not take a value".into());
                }
                opts.sandbox = true;
            }
            "--no-mods" | "--no-plugins" if inline.is_none() => opts.no_mods = true,
            "--no-lsp" => {
                if inline.is_some() {
                    return Err("--no-lsp does not take a value".into());
                }
                opts.no_lsp = true;
            }
            "--code-mode" => {
                if inline.is_some() {
                    return Err("--code-mode does not take a value".into());
                }
                opts.code_mode = true;
            }
            "--slim" => {
                if inline.is_some() {
                    return Err("--slim does not take a value".into());
                }
                opts.slim = true;
            }
            "-p" | "--print" => opts.prompt = Some(take_val(flag, inline, &mut args, true)?),
            "--json" => {
                if inline.is_some() {
                    return Err("--json does not take a value".into());
                }
                opts.json = true;
            }
            "--yolo" => {
                if inline.is_some() {
                    return Err("--yolo does not take a value".into());
                }
                opts.yolo = true;
            }
            "-h" | "--help" => return Ok(Action::Help),
            "-V" | "--version" => return Ok(Action::Version),
            _ => return Err(format!("unknown argument: {raw}")),
        }
    }
    if opts.json && opts.prompt.is_none() {
        return Err("--json can only be used with -p/--print".into());
    }
    if opts.pick && opts.prompt.is_some() {
        return Err("-r/--resume without a session ID cannot be used with -p/--print (use -c or -r <id>)".into());
    }
    Ok(Action::Run(opts))
}

/// Store a transient CLI override flag in `cfg.raw` without mutating the default provider config.
fn set_raw_flag(cfg: &mut config::Config, key: &str, val: serde_json::Value) {
    if !cfg.raw.is_object() {
        cfg.raw = serde_json::json!({});
    }
    cfg.raw[key] = val;
}

fn main() {
    #[cfg(windows)]
    tools::no_inherit_std_handles();
    // Every request is a new buffer of up to megabytes. By default glibc stops returning those to
    // the system after the first few and leaves holes in the heap: memory grew with every turn.
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    // SAFETY: sets an integer option, before any other thread exists.
    unsafe {
        libc::mallopt(libc::M_MMAP_THRESHOLD, 128 << 10);
    }
    let args: Vec<_> = std::env::args().skip(1).collect();
    if args.first().is_some_and(|s| s == tools::COPY) {
        return tools::copy_stdin();
    }
    if matches!(args.first().map(String::as_str), Some("background" | "attach" | "__host")) {
        return check(background::run(&args));
    }
    if args.first().is_some_and(|s| s == "__app_worker") {
        return check(app::worker());
    }
    if args.first().is_some_and(|s| s == "race") {
        return check(race::run(&args[1..]).map(|s| println!("{s}")));
    }
    let action = match parse_args(args.into_iter()) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("atom: {e}\n\n{HELP}");
            std::process::exit(2);
        }
    };
    let opts = match action {
        Action::Login => return check(config::login()),
        Action::Models => return check(list_models()),
        Action::Mcp => return list_mcp(),
        Action::Selftest => return check(agent::selftest()),
        Action::Serve(addr, read_only) => return check(cluster::serve(addr, read_only)),
        Action::ServeLocal(port) => return check(cluster::serve_local(port)),
        Action::Pair(addr, code) => return check(cluster::pair(&addr, &code)),
        Action::Unpair(name) => return check(cluster::unpair(&name)),
        Action::Mods(a) => return check(mods::cli(&a)),
        Action::Skills(a) => return check(skills::cli(&a)),
        Action::Update => return check(update::run()),
        Action::Help => return println!("{HELP}"),
        Action::Version => return println!("atom {}", env!("CARGO_PKG_VERSION")),
        Action::Run(o) => o,
    };

    // An invalid file stops here: `atom login` would otherwise start over it.
    let load = || config::try_load().unwrap_or_else(|e| fail(e));
    let mut cfg = match load() {
        Some(c) => c,
        None if opts.prompt.is_some() => fail("not logged in; run `atom login`".into()),
        None => {
            check(config::login());
            load().unwrap_or_else(|| fail("no usable config after login".into()))
        }
    };
    if let Some(m) = opts.model {
        settings::set_by_flag("model", "--model");
        set_raw_flag(&mut cfg, "_cli_model_arg", serde_json::Value::String(m));
    }
    if let Some(effort) = opts.effort {
        settings::set_by_flag("effort", "--effort");
        set_raw_flag(&mut cfg, "_cli_effort_arg", serde_json::Value::String(effort));
    }
    if let Some(id) = opts.resume_id {
        set_raw_flag(&mut cfg, "_resume_id", serde_json::Value::String(id));
    }
    if let Some(w) = opts.wire {
        settings::set_by_flag("wire", "--wire");
        set_raw_flag(&mut cfg, "wire", serde_json::Value::String(w));
    }
    if opts.sandbox {
        settings::set_by_flag("sandbox", "--sandbox");
        set_raw_flag(&mut cfg, "sandbox", serde_json::Value::Bool(true));
        if !tools::sandbox_available() {
            fail(format!("--sandbox: {}", tools::NO_SANDBOX));
        }
    }
    if opts.no_lsp {
        settings::set_by_flag("lsp", "--no-lsp");
        set_raw_flag(&mut cfg, "lsp", serde_json::Value::Bool(false));
    }
    if opts.slim {
        settings::set_by_flag("context_mode", "--slim");
        set_raw_flag(&mut cfg, "context_mode", serde_json::Value::String("slim".into()));
    }
    mods::start(&mut cfg, opts.no_mods);
    lsp::set_enabled(cfg.lsp_enabled());
    // Python-only code mode is opt-in: `--code-mode`, or `"code_mode": true` in
    // config.json. By default the model has both: every tool directly (several
    // per response, run in parallel) and the same tools as `atom.*` in python
    // for chains. Without a `python3` there is nothing to run the scripts.
    for (given, key, flag) in [
        (opts.code_mode, "code_mode", "--code-mode"),
        (opts.no_mods, "mods", "--no-mods"),
        (opts.yolo, "auto_accept", "--yolo"),
    ] {
        if given {
            settings::set_by_flag(key, flag);
        }
    }
    let want_code = opts.code_mode || cfg.raw["code_mode"].as_bool().unwrap_or(false);
    if want_code && !tools::set_code_mode(true) {
        eprintln!("atom: warning: code mode needs python3 on PATH; continuing with the individual tools");
    }
    let yolo = opts.yolo || settings::on(&cfg.raw, "auto_accept");
    // Everything is approved from the start, as it always is with -p.
    if yolo || opts.prompt.is_some() {
        lsp::trust_all();
    }
    let res = match opts.prompt {
        Some(p) => agent::print_mode(cfg, p, opts.resume, opts.json),
        None => tui::run(cfg, opts.resume, yolo, opts.pick),
    };
    lsp::stop_all();
    tools::drop_root();
    check(res)
}

fn list_models() -> Res<()> {
    let cfg = config::load();
    let provs: Vec<providers::Provider> = match &cfg {
        Some(c) => providers::all(c),
        None => providers::discover(&config::home(), &|k| std::env::var(k).ok()),
    };
    if provs.is_empty() {
        return Err("no providers configured or discovered; run `atom login`".into());
    }
    let raw = cfg.as_ref().map(|c| c.raw.clone()).unwrap_or_else(|| serde_json::json!({}));
    let handles: Vec<_> = provs
        .into_iter()
        .map(|p| {
            let base_cfg = cfg.clone();
            let raw = raw.clone();
            std::thread::spawn(move || {
                let c = if p.name == "default" {
                    base_cfg
                } else {
                    config::for_provider(&raw, &p).or_else(|| {
                        let stub = serde_json::json!({"auth": p.auth.name(), "base_url": p.base_url, "api_key": p.api_key});
                        config::for_provider(&stub, &p)
                    })
                };
                let res = match c {
                    Some(c) => api::Api::new(c).models_within(Duration::from_secs(6)),
                    None => Err("cannot build config for provider".into()),
                };
                (p, res)
            })
        })
        .collect();

    let mut any_ok = false;
    let mut last_err = None;
    let mut first_group = true;
    for h in handles {
        let Ok((p, res)) = h.join() else { continue };
        match res {
            Ok(list) => {
                any_ok = true;
                if !first_group {
                    println!();
                }
                first_group = false;
                println!("{} ({}) — {} model{}:", p.name, p.source, list.len(), if list.len() == 1 { "" } else { "s" });
                for m in list {
                    let id = if p.name == "default" { m.id } else { format!("{}:{}", p.name, m.id) };
                    let ctx = m.ctx.map_or(String::new(), |c| format!("  {}k", c / 1000));
                    println!("  {id}{ctx}");
                }
                if p.auth == config::Auth::Google {
                    println!("  (models reported by the Antigravity CLI / login; other models need your own API key provider)");
                }
            }
            Err(e) => {
                eprintln!("atom: {} ({}): {e}", p.name, p.source);
                last_err = Some(e);
            }
        }
    }
    if any_ok {
        Ok(())
    } else {
        Err(last_err.unwrap_or_else(|| "could not list models from any provider".into()))
    }
}

fn list_mcp() {
    mcp::start(&std::env::current_dir().unwrap_or_default());
    mcp::wait(Duration::from_secs(90));
    for l in mcp::status() {
        println!("{l}");
    }
    let (defs, _) = mcp::defs(false, false);
    for d in defs {
        let desc = d["description"].as_str().unwrap_or("").lines().next().unwrap_or("");
        println!("  {}  {}", d["name"].as_str().unwrap_or(""), desc.chars().take(80).collect::<String>());
    }
    mcp::stop();
}

fn check(r: Res<()>) {
    if let Err(e) = r {
        fail(e)
    }
}

fn fail(e: String) -> ! {
    eprintln!("atom: {e}");
    std::process::exit(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<Action, String> {
        parse_args(args.iter().map(|s| s.to_string()))
    }

    #[test]
    fn mods_cli_and_session_opt_out() {
        for alias in ["plugins", "mods"] {
            assert_eq!(parse(&[alias, "enable", "hello"]).unwrap(), Action::Mods(vec!["enable".into(), "hello".into()]));
        }
        for flag in ["--no-mods", "--no-plugins"] {
            let Action::Run(opts) = parse(&[flag, "-p", "hello"]).unwrap() else { panic!() };
            assert!(opts.no_mods);
            assert!(parse(&[&format!("{flag}=true")]).is_err());
        }
    }

    #[test]
    fn cli_flags_parse_strictly_and_support_equals_syntax() {
        let Action::Run(o) = parse(&["-c", "--model=openai:gpt-5", "--effort=high", "--yolo"]).unwrap() else {
            panic!("expected Run");
        };
        assert!(o.resume && o.yolo);
        assert_eq!(o.model.as_deref(), Some("openai:gpt-5"));
        assert_eq!(o.effort.as_deref(), Some("high"));

        let Action::Run(o) = parse(&["-p", "review diff", "--json", "-r", "123456"]).unwrap() else {
            panic!("expected Run");
        };
        assert_eq!(o.prompt.as_deref(), Some("review diff"));
        assert!(o.json);
        assert_eq!(o.resume_id.as_deref(), Some("123456"));
        assert!(!o.pick);

        // `-r` alone sets picker mode; `-r=<id>` sets direct resume.
        let Action::Run(o) = parse(&["-r"]).unwrap() else { panic!() };
        assert!(o.pick && o.resume_id.is_none());
        let Action::Run(o) = parse(&["--resume=abc"]).unwrap() else { panic!() };
        assert!(!o.pick && o.resume_id.as_deref() == Some("abc"));

        // `serve --addr` strict parsing
        assert_eq!(parse(&["serve", "--addr=127.0.0.1:7477"]).unwrap(), Action::Serve(Some("127.0.0.1:7477".into()), false));
        assert_eq!(parse(&["serve", "--read-only"]).unwrap(), Action::Serve(None, true));
        assert!(parse(&["serve", "--local", "--read-only"]).is_err());
        assert_eq!(parse(&["unpair", "phone"]).unwrap(), Action::Unpair("phone".into()));
        assert!(parse(&["unpair"]).is_err());
        assert!(parse(&["serve", "--addr"]).is_err());
        assert!(parse(&["serve", "--addr="]).is_err());

        // Missing or invalid values error cleanly.
        assert!(parse(&["-m"]).is_err());
        assert!(parse(&["--model="]).is_err());
        assert!(parse(&["-p"]).is_err());
        assert!(parse(&["--effort"]).is_err());
        assert!(parse(&["--effort", "extreme"]).is_err());
        // The per-turn tool-round cap is gone, so `--max-turns` is no longer a flag.
        assert!(parse(&["--max-turns", "5"]).is_err());
        assert!(parse(&["--max-turns=15"]).is_err());
        assert!(parse(&["--resume="]).is_err());
        assert!(parse(&["--json"]).is_err());
        assert!(parse(&["-r", "-p", "hi"]).is_err());

        // New Wave 2B flags: --sandbox, --no-lsp, --wire, --code-mode
        let Action::Run(o) = parse(&["--sandbox", "--no-lsp", "--wire=responses", "--code-mode"]).unwrap() else {
            panic!("expected Run");
        };
        assert!(o.sandbox && o.no_lsp && o.code_mode);
        assert_eq!(o.wire.as_deref(), Some("responses"));

        let Action::Run(o) = parse(&["--wire", "completions"]).unwrap() else { panic!() };
        assert_eq!(o.wire.as_deref(), Some("completions"));
        let Action::Run(o) = parse(&["--wire=auto"]).unwrap() else { panic!() };
        assert_eq!(o.wire.as_deref(), Some("auto"));

        // Strict rejection of bad values / inline values on boolean flags.
        assert!(parse(&["--sandbox=true"]).is_err());
        assert!(parse(&["--no-lsp=1"]).is_err());
        assert!(parse(&["--wire"]).is_err());
        assert!(parse(&["--wire="]).is_err());
        assert!(parse(&["--wire=invalid"]).is_err());

        // --slim boolean flag parses cleanly and rejects inline values.
        let Action::Run(o) = parse(&["--slim"]).unwrap() else { panic!() };
        assert!(o.slim);
        assert!(parse(&["--slim=true"]).is_err());
        assert!(HELP.contains("--slim"));
    }

    #[test]
    fn cli_override_flags_preserve_default_provider_config() {
        let mut cfg = config::Config {
            raw: serde_json::json!({
                "auth": "anthropic",
                "api_key": "k-ant",
                "model": "claude-opus-5-5",
                "providers": {
                    "myoa": {"auth": "openai", "base_url": "https://oa.example/v1", "api_key": "k-oa"}
                }
            }),
            auth: config::Auth::Anthropic,
            base_url: "https://api.anthropic.com".into(),
            api_key: "k-ant".into(),
            model: "claude-opus-5-5".into(),
            max_tokens: 32_000,
            effort: None,
            compact_at: 256_000,
            fallbacks: false,
            threads: false,
            eager: false,
            fast: false,
            keepalive_min: 0,
            show_thinking: true,
            compact_auto: true,
            compact_cap: 256_000,
            search: Default::default(),
            subagent_model: None,
        };
        set_raw_flag(&mut cfg, "_cli_model_arg", serde_json::Value::String("myoa:gpt-5".into()));
        set_raw_flag(&mut cfg, "_cli_effort_arg", serde_json::Value::String("high".into()));
        set_raw_flag(&mut cfg, "context_mode", serde_json::Value::String("slim".into()));
        // Default provider config stays intact for Agent::home; overrides travel via _cli_*_arg.
        assert_eq!(cfg.auth, config::Auth::Anthropic);
        assert_eq!(cfg.base_url, "https://api.anthropic.com");
        assert_eq!(cfg.api_key, "k-ant");
        assert_eq!(cfg.model, "claude-opus-5-5");
        assert_eq!(cfg.raw["_cli_model_arg"], "myoa:gpt-5");
        assert_eq!(cfg.raw["_cli_effort_arg"], "high");
        assert_eq!(cfg.context_mode(), "slim");
    }
}
