mod agent;
mod api;
mod config;
mod interop;
mod mcp;
mod media;
mod net;
mod providers;
mod team;
mod tools;
mod tui;

pub type Res<T> = Result<T, String>;

const HELP: &str = "atom - tiny terminal coding agent

usage: atom [options]        interactive session
       atom login            pick a provider: Claude Code, API keys, local servers
       atom models           list the provider's models
       atom mcp              connect the configured MCP servers and list their tools

options:
  -c, --continue     resume the last session in this directory
  -r, --resume       pick a saved session to resume
  -m, --model NAME   override the model
  -p, --print TEXT   run one prompt non-interactively (auto-approves tools)
      --yolo         auto-approve tool calls
  -h, --help         this help
  -V, --version      print version";

fn main() {
    let mut args = std::env::args().skip(1);
    let (mut resume, mut model, mut prompt, mut yolo, mut pick) = (false, None, None, false, false);
    while let Some(a) = args.next() {
        match a.as_str() {
            "login" => return check(config::login()),
            "models" => return check(list_models()),
            "mcp" => return list_mcp(),
            "-c" | "--continue" => resume = true,
            "-r" | "--resume" => pick = true,
            "-m" | "--model" => model = args.next(),
            "-p" | "--print" => prompt = args.next(),
            "--yolo" => yolo = true,
            "-h" | "--help" => return println!("{HELP}"),
            "-V" | "--version" => return println!("atom {}", env!("CARGO_PKG_VERSION")),
            _ => {
                eprintln!("unknown argument: {a}\n\n{HELP}");
                std::process::exit(2)
            }
        }
    }
    let mut cfg = match config::load() {
        Some(c) => c,
        None if prompt.is_some() => fail("not logged in; run `atom login`".into()),
        None => {
            check(config::login());
            config::load().unwrap_or_else(|| fail("no usable config after login".into()))
        }
    };
    if let Some(m) = model {
        cfg.model = m;
    }
    check(match prompt {
        Some(p) => agent::print_mode(cfg, p, resume),
        None => tui::run(cfg, resume, yolo, pick),
    })
}

fn list_models() -> Res<()> {
    let cfg = config::load().ok_or("not logged in; run `atom login`")?;
    for m in api::Api::new(cfg).models()? {
        let ctx = m.ctx.map_or(String::new(), |c| format!("  {}k", c / 1000));
        println!("{}{ctx}", m.id);
    }
    Ok(())
}

fn list_mcp() {
    mcp::start(&std::env::current_dir().unwrap_or_default());
    mcp::wait(std::time::Duration::from_secs(90));
    for l in mcp::status() {
        println!("{l}");
    }
    let (defs, _) = mcp::defs(false);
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
