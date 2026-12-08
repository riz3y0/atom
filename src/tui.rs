//! Full-screen TUI: header, scrollable transcript, input box, footer.
//! Each frame is diffed against the previous one; only changed rows are written.

use crate::Res;
use crate::agent::{Agent, Cmd, Ev, Stats};
use crate::config::{self, Auth, Config, data_dir};
use crate::providers::{self, Provider};
use crate::tools;
use crossterm::event::{
    self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture, Event, KeyCode,
    KeyEvent, KeyEventKind, KeyModifiers, KeyboardEnhancementFlags, MouseEventKind, PopKeyboardEnhancementFlags,
    PushKeyboardEnhancementFlags,
};
use crossterm::terminal::{
    self, BeginSynchronizedUpdate, Clear, ClearType, EndSynchronizedUpdate, EnterAlternateScreen, LeaveAlternateScreen,
};
use crossterm::{cursor, queue};
use serde_json::Value;
use std::collections::VecDeque;
use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};
use unicode_width::UnicodeWidthChar;

const RST: &str = "\x1b[0m";
const BOLD: &str = "\x1b[1m";
const DIM: &str = "\x1b[2m";
const REV: &str = "\x1b[7m";
const RED: &str = "\x1b[31m";
const GREEN: &str = "\x1b[32m";
const YELLOW: &str = "\x1b[33m";
const ACCENT: &str = "\x1b[38;5;208m";
const SPIN: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
/// Re-send the cache shortly before its 5-minute TTL runs out.
const PING_EVERY: Duration = Duration::from_secs(240);
const MAX_INPUT_ROWS: usize = 8;

const EFFORTS: [(&str, &str); 6] = [
    ("low", "fastest, fewest tokens"),
    ("medium", "balanced"),
    ("high", "more thorough"),
    ("xhigh", "for hard agentic work"),
    ("max", "slowest, most thorough"),
    ("default", "the model's default"),
];

struct Entry {
    /// Text the entry completes to (and submits when `run`).
    label: String,
    desc: String,
    run: bool,
}

/// (name, description, takes an argument)
const COMMANDS: [(&str, &str, bool); 13] = [
    ("help", "keys and commands", false),
    ("clear", "start a new session", false),
    ("compact", "summarize the conversation to free context", false),
    ("model", "show or set the model", true),
    ("effort", "low, medium, high, xhigh, max, or default", true),
    ("fast", "toggle fast output mode (supported models, premium price)", false),
    ("resume", "switch to a saved session of this directory", true),
    ("fork", "branch this session into a new one", false),
    ("mcp", "MCP servers and their tools", false),
    ("agents", "the agent team: who is doing what", false),
    ("login", "switch provider or account", false),
    ("providers", "providers found on this machine, with model counts", false),
    ("exit", "quit (resume later with atom -c)", false),
];
const KEYS: &str = "!cmd runs a shell command (its output joins the next turn) · ctrl+o expands reasoning · ctrl+b sends a running command to the background · enter while busy queues (queued messages go together as one) · ctrl+enter sends everything queued now (a running command goes to the background, a generating model is interrupted) · ctrl+v pastes a clipboard image · enter send · shift+enter, alt+enter or ctrl+j newline · esc interrupt · shift+tab auto-accept · pgup/pgdn or wheel scroll (shift+drag selects text) · ctrl+l redraw · ctrl+c clear/quit";

enum Msg {
    Term(Event),
    Ev(Ev),
}

pub fn run(cfg: Config, resume: bool, yolo: bool, pick: bool) -> Res<()> {
    let auto = Arc::new(AtomicBool::new(yolo));
    let cancel = Arc::new(AtomicBool::new(false));
    let opts = Opts {
        model: cfg.model.clone(),
        effort: cfg.effort.clone(),
        fast: cfg.fast,
        keepalive_min: cfg.keepalive_min,
        anthropic: cfg.auth != Auth::OpenAI,
    };
    let net_cfg = cfg.clone();
    let agent = Agent::new(cfg, resume, auto.clone(), cancel.clone())?;
    let (history, stats, detach, sid, steer) = (agent.history(), agent.stats(), agent.detach(), agent.session_id(), agent.steer.clone());
    let (tx, rx) = mpsc::channel::<Msg>();
    let (ctx, crx) = mpsc::channel::<Cmd>();
    spawn_agent(agent, crx, tx.clone());

    enter()?;
    std::panic::set_hook(Box::new(|p| {
        leave();
        eprintln!("{p}");
    }));
    let paused = Arc::new(AtomicBool::new(false));
    spawn_input(tx.clone(), paused.clone());

    let mut ui = Ui::new(ctx, auto, cancel, paused, opts, stats);
    (ui.cfg, ui.tx, ui.detach, ui.steer) = (Some(net_cfg), Some(tx), detach, steer);
    ui.has_convo = !history.is_empty();
    for (role, t) in history {
        ui.items.push(Item::new(match role {
            "user" => Kind::User(t),
            "assistant" => Kind::Text(t),
            _ => Kind::Note(format!("● {t}")),
        }));
    }
    ui.session = sid;
    if pick {
        ui.set_input("/resume ");
    }
    if ui.items.is_empty() {
        ui.note("type a task, or / for commands");
    }
    // Off the agent thread: a prompt sent right away never waits on it.
    // The request also opens the shared connection pool.
    ui.discover(false);
    loop {
        ui.draw();
        let m = match ui.wake() {
            Some(d) => match rx.recv_timeout(d) {
                Ok(m) => Some(m),
                Err(mpsc::RecvTimeoutError::Timeout) => None,
                Err(_) => break,
            },
            None => match rx.recv() {
                Ok(m) => Some(m),
                Err(_) => break,
            },
        };
        if let Some(m) = m {
            ui.handle(m);
        }
        while let Ok(m) = rx.try_recv() {
            ui.handle(m);
        }
        if ui.quit {
            break;
        }
        ui.tick();
    }
    leave();
    tools::kill_jobs();
    crate::mcp::stop();
    crate::team::shutdown();
    println!("atom: session saved · resume with `atom -c`");
    Ok(())
}

fn enter() -> Res<()> {
    terminal::enable_raw_mode().map_err(|e| format!("raw mode: {e}"))?;
    let mut o = std::io::stdout();
    let _ = queue!(o, EnterAlternateScreen, EnableBracketedPaste, EnableMouseCapture);
    // Separately: terminals without the keyboard protocol (and the classic
    // Windows console) refuse it, which mustn't stop the rest.
    let _ = queue!(o, PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES));
    let _ = o.flush();
    Ok(())
}

fn leave() {
    let mut o = std::io::stdout();
    let _ = queue!(o, PopKeyboardEnhancementFlags);
    let _ = queue!(o, DisableMouseCapture, DisableBracketedPaste, LeaveAlternateScreen, cursor::Show);
    let _ = o.flush();
    let _ = terminal::disable_raw_mode();
}

fn spawn_agent(mut a: Agent, rx: mpsc::Receiver<Cmd>, tx: mpsc::Sender<Msg>) {
    thread::spawn(move || {
        let mut emit = |e: Ev| {
            let _ = tx.send(Msg::Ev(e));
        };
        for c in rx {
            match c {
                Cmd::Prompt(t) => a.turn(t, &mut emit),
                Cmd::Compact => a.compact_now(&mut emit),
                Cmd::Resume(id) => a.resume(&id, &mut emit),
                Cmd::Fork => a.fork_session(&mut emit),
                Cmd::Clear => {
                    if let Err(e) = a.clear() {
                        emit(Ev::Error(e));
                    }
                    emit(Ev::Session(a.session_id(), vec![]));
                    emit(Ev::Stats(a.stats()));
                }
                // Model and effort are fixed per thread: start a new one.
                Cmd::Model(m) => a.set_model(m, &mut emit),
                Cmd::Effort(e) => {
                    a.api.cfg.effort = e;
                    a.api.reset_thread();
                }
                Cmd::Fast(f) => {
                    a.api.cfg.fast = f;
                    a.api.reset_thread();
                }
                Cmd::Config(c) => a.set_config(c, &mut emit),
                Cmd::SetModels(m) => a.set_models(m, &mut emit),
                Cmd::Providers(p) => a.set_providers(p),
                Cmd::Shell(c) => a.shell(c, &mut emit),
                Cmd::Wake => a.wake(&mut emit),
                Cmd::Ping => a.ping(&mut emit),
                Cmd::Warm(cache) => a.warm(cache, &mut emit),
            }
        }
    });
}

/// Reads terminal events; `paused` hands stdin to a cooked-mode prompt.
fn spawn_input(tx: mpsc::Sender<Msg>, paused: Arc<AtomicBool>) {
    thread::spawn(move || {
        loop {
            if paused.load(Relaxed) {
                thread::sleep(Duration::from_millis(30));
                continue;
            }
            match event::poll(Duration::from_millis(100)) {
                Ok(true) => match event::read() {
                    Ok(e) => {
                        if tx.send(Msg::Term(e)).is_err() {
                            break;
                        }
                    }
                    Err(_) => break,
                },
                Ok(false) => {}
                Err(_) => break,
            }
        }
    });
}

struct Opts {
    model: String,
    effort: Option<String>,
    fast: bool,
    keepalive_min: u64,
    anthropic: bool,
}

enum Kind {
    User(String),
    Text(String),
    /// Reasoning: live while `end` is None, then one folded line.
    Think { text: String, start: Instant, end: Option<Instant> },
    Tool { id: String, name: String, input: Value, start: Instant, tail: String, done: Option<(bool, String)> },
    Note(String),
    Error(String),
}

/// A transcript entry with its rendered rows, cached per width.
struct Item {
    kind: Kind,
    lines: Vec<String>,
    w: usize,
    /// Bytes of streamed text revealed so far (smooths bursty streams).
    shown: usize,
}

impl Item {
    fn new(kind: Kind) -> Self {
        Item { kind, lines: vec![], w: 0, shown: usize::MAX }
    }

    /// For text that streams in: revealed progressively.
    fn streaming(kind: Kind) -> Self {
        Item { shown: 0, ..Item::new(kind) }
    }

    fn live(&self) -> bool {
        matches!(self.kind, Kind::Tool { done: None, .. } | Kind::Think { end: None, .. })
    }

    fn text_len(&self) -> usize {
        match &self.kind {
            Kind::Text(t) | Kind::Think { text: t, .. } => t.len(),
            _ => 0,
        }
    }

    fn revealing(&self) -> bool {
        self.shown < self.text_len()
    }
}

struct Ui {
    cmd: mpsc::Sender<Cmd>,
    /// For background lookups (discovery, connection warm-up).
    cfg: Option<Config>,
    tx: Option<mpsc::Sender<Msg>>,
    detach: Arc<std::sync::atomic::AtomicU64>,
    /// ctrl+enter messages the running turn hasn't taken yet.
    steer: Arc<Mutex<Vec<String>>>,
    auto: Arc<AtomicBool>,
    cancel: Arc<AtomicBool>,
    paused: Arc<AtomicBool>,
    o: Opts,
    stats: Stats,
    cwd: String,
    items: Vec<Item>,
    /// Rows scrolled up from the bottom (0 = follow output).
    scroll: usize,
    last_total: usize,
    input: Vec<char>,
    cur: usize,
    sel: usize,
    hist: Vec<String>,
    hidx: usize,
    draft: String,
    running: bool,
    started: Instant,
    status: String,
    ask: Option<(String, mpsc::Sender<char>)>,
    /// A running command's input prompt, and the message draft set aside for it.
    reply: Option<(String, mpsc::Sender<Option<String>>)>,
    set_aside: (Vec<char>, usize),
    queue: VecDeque<String>,
    prev: Vec<String>,
    has_convo: bool,
    models: Vec<(String, Option<u64>)>,
    providers: Vec<Provider>,
    models_asked: bool,
    session: String,
    /// Streamed text and reasoning this turn, for the live token counter.
    turn_chars: usize,
    last_reveal: Instant,
    /// ctrl+o: show full reasoning of finished thinking blocks.
    expand: bool,
    /// Loaded when the /resume picker opens.
    sessions: Vec<crate::agent::SessionInfo>,
    last_cache: Instant,
    last_conn: Instant,
    pings: u64,
    quit: bool,
}

impl Ui {
    fn new(
        cmd: mpsc::Sender<Cmd>,
        auto: Arc<AtomicBool>,
        cancel: Arc<AtomicBool>,
        paused: Arc<AtomicBool>,
        o: Opts,
        stats: Stats,
    ) -> Self {
        let hist: Vec<String> = std::fs::read_to_string(data_dir().join("history"))
            .unwrap_or_default()
            .lines()
            .filter_map(|l| serde_json::from_str(l).ok())
            .collect();
        let hist = hist[hist.len().saturating_sub(500)..].to_vec();
        let cwd = std::env::current_dir().map(|p| p.display().to_string()).unwrap_or_default();
        let home = config::home().display().to_string();
        let cwd = cwd.strip_prefix(&home).map_or(cwd.clone(), |r| format!("~{r}"));
        Ui {
            cmd,
            cfg: None,
            tx: None,
            detach: Arc::default(),
            steer: Arc::default(),
            auto,
            cancel,
            paused,
            o,
            stats,
            cwd,
            items: vec![],
            scroll: 0,
            last_total: 0,
            input: vec![],
            cur: 0,
            sel: 0,
            hidx: hist.len(),
            hist,
            draft: String::new(),
            running: false,
            started: Instant::now(),
            status: String::new(),
            ask: None,
            reply: None,
            set_aside: (vec![], 0),
            queue: VecDeque::new(),
            prev: vec![],
            has_convo: false,
            models: vec![],
            providers: vec![],
            models_asked: false,
            session: String::new(),
            turn_chars: 0,
            last_reveal: Instant::now(),
            expand: false,
            sessions: vec![],
            last_cache: Instant::now(),
            last_conn: Instant::now(),
            pings: 0,
            quit: false,
        }
    }

    fn discover(&self, explicit: bool) {
        let (Some(mut cfg), Some(tx)) = (self.cfg.clone(), self.tx.clone()) else { return };
        cfg.model = self.o.model.clone();
        thread::spawn(move || {
            let ev = |e| {
                let _ = tx.send(Msg::Ev(e));
            };
            // Every other provider lists its models in parallel, with a short timeout.
            let found = providers::all(&cfg);
            ev(Ev::Providers(found.clone()));
            let others: Vec<_> = found
                .into_iter()
                .skip(1)
                .map(|p| {
                    let raw = cfg.raw.clone();
                    thread::spawn(move || {
                        let list = config::for_provider(&raw, &p).and_then(|c| crate::api::Api::new(c).models_within(Duration::from_secs(3)).ok());
                        (p.name, list.unwrap_or_default())
                    })
                })
                .collect();
            // The config's own models stay unprefixed, as before.
            let mut list = vec![];
            let mut ok = false;
            match crate::api::Api::new(cfg.clone()).models() {
                Ok(l) => {
                    if let Some(h) = crate::agent::model_hint(&cfg.model, &l) {
                        ev(Ev::Error(h));
                    }
                    list = l;
                    ok = true;
                }
                Err(e) if explicit => ev(Ev::Info(format!("model list unavailable: {e}"))),
                Err(_) => {}
            }
            for h in others {
                let (name, ms) = h.join().unwrap_or_default();
                list.extend(ms.into_iter().map(|m| crate::api::ModelInfo { id: format!("{name}:{}", m.id), ctx: m.ctx }));
            }
            if ok || !list.is_empty() {
                ev(Ev::Models(list));
            }
        });
    }

    fn warm_conn(&self) {
        if let Some(cfg) = self.cfg.clone() {
            thread::spawn(move || crate::api::Api::new(cfg).warm());
        }
    }

    /// Save a clipboard image and put its path in the input; it's attached
    /// when the prompt is sent.
    fn paste_image(&mut self) {
        let grab_raw = |cmd: &str, args: &[&str]| {
            std::process::Command::new(cmd).args(args).stderr(std::process::Stdio::null()).output().ok().filter(|o| o.status.success()).map(|o| o.stdout)
        };
        let grab = |cmd: &str, args: &[&str]| {
            std::process::Command::new(cmd)
                .args(args)
                .stderr(std::process::Stdio::null())
                .output()
                .ok()
                .filter(|o| o.status.success() && crate::media::sniff(&o.stdout).is_some())
                .map(|o| o.stdout)
        };
        let img = if cfg!(target_os = "macos") {
            // AppleScript hands the PNG over as «data PNGf<hex>».
            grab_raw("osascript", &["-e", "the clipboard as «class PNGf»"]).and_then(|o| {
                let s = String::from_utf8_lossy(&o);
                let hex = s.trim().strip_prefix("«data PNGf")?.strip_suffix('»')?.to_string();
                (0..hex.len()).step_by(2).map(|i| u8::from_str_radix(hex.get(i..i + 2)?, 16).ok()).collect::<Option<Vec<u8>>>()
            })
        } else if cfg!(windows) {
            let ps = "Add-Type -AssemblyName System.Windows.Forms; $i = [Windows.Forms.Clipboard]::GetImage(); if ($i) { $m = New-Object IO.MemoryStream; $i.Save($m, [Drawing.Imaging.ImageFormat]::Png); [Convert]::ToBase64String($m.ToArray()) }";
            grab_raw("powershell", &["-NoProfile", "-STA", "-Command", ps]).and_then(|o| crate::media::unbase64(String::from_utf8_lossy(&o).trim()))
        } else {
            grab("wl-paste", &["--no-newline", "--type", "image/png"]).or_else(|| grab("xclip", &["-selection", "clipboard", "-t", "image/png", "-o"]))
        }
        .filter(|b| crate::media::sniff(b).is_some());
        let Some(img) = img else {
            return self.note("no image in the clipboard (paste text with your terminal's paste key)");
        };
        let dir = data_dir().join("pastes");
        let p = dir.join(format!("paste-{}.png", config::now_ms()));
        if std::fs::create_dir_all(&dir).and_then(|_| std::fs::write(&p, &img)).is_err() {
            return self.note("could not save the pasted image");
        }
        let lead = if self.cur > 0 && self.input[self.cur - 1] != ' ' { " " } else { "" };
        for c in format!("{lead}{} ", p.display()).chars() {
            self.insert(c);
        }
    }

    fn send(&self, c: Cmd) {
        let _ = self.cmd.send(c);
    }

    fn note(&mut self, s: impl Into<String>) {
        self.items.push(Item::new(Kind::Note(s.into())));
    }

    fn open_think(&mut self) {
        if !matches!(self.items.last(), Some(Item { kind: Kind::Think { end: None, .. }, .. })) {
            self.items.push(Item::streaming(Kind::Think { text: String::new(), start: Instant::now(), end: None }));
        }
    }

    fn close_think(&mut self) {
        if let Some(it) = self.items.last_mut() {
            if let Kind::Think { end: e @ None, .. } = &mut it.kind {
                *e = Some(Instant::now());
                it.w = 0;
                it.shown = usize::MAX;
            }
        }
    }

    fn tool(&mut self, id: &str) -> Option<&mut Item> {
        self.items.iter_mut().rev().find(|it| matches!(&it.kind, Kind::Tool { id: i, .. } if i == id))
    }

    // ---- timers: spinner, cache keep-alive ----

    fn ping_due(&self) -> Option<Instant> {
        let max = self.o.keepalive_min * 60 / PING_EVERY.as_secs();
        (self.o.anthropic && self.has_convo && self.pings < max).then(|| self.last_cache + PING_EVERY)
    }

    fn wake(&self) -> Option<Duration> {
        // ~60 fps while text is being revealed, spinner rate otherwise.
        if self.items.iter().rev().take(4).any(Item::revealing) {
            return Some(Duration::from_millis(16));
        }
        if self.running || self.items.iter().rev().take(20).any(Item::live) {
            return Some(Duration::from_millis(80));
        }
        if crate::agent::background_running() || crate::agent::news() {
            return Some(Duration::from_millis(500));
        }
        self.ping_due().map(|t| t.saturating_duration_since(Instant::now()))
    }

    fn tick(&mut self) {
        // Teammates' messages and reports, one short line each.
        for n in crate::team::ui_notes() {
            self.note(n);
        }
        // Background work finished while idle: the model goes on with it.
        if !self.running && self.has_convo && crate::agent::news() {
            self.note("background work finished; the model continues");
            self.begin("thinking");
            self.send(Cmd::Wake);
            return;
        }
        if !self.running && self.ping_due().is_some_and(|t| Instant::now() >= t) {
            self.send(Cmd::Ping);
            self.last_cache = Instant::now();
            self.pings += 1;
        }
    }

    /// First keystroke after a pause: reconnect, and re-warm an expired
    /// cache while the user is still typing.
    fn prewarm(&mut self) {
        if self.running {
            return;
        }
        if self.o.anthropic && self.o.keepalive_min > 0 && self.has_convo && self.last_cache.elapsed() > PING_EVERY {
            self.send(Cmd::Warm(true));
            self.last_cache = Instant::now();
            self.last_conn = Instant::now();
        } else if self.last_conn.elapsed() > Duration::from_secs(30) {
            self.warm_conn();
            self.last_conn = Instant::now();
        }
    }

    // ---- events ----

    fn handle(&mut self, m: Msg) {
        match m {
            Msg::Ev(e) => self.on_ev(e),
            Msg::Term(Event::Key(k)) if k.kind != KeyEventKind::Release => self.on_key(k),
            Msg::Term(Event::Paste(s)) => {
                for c in s.replace("\r\n", "\n").replace('\r', "\n").chars() {
                    self.insert(c);
                }
            }
            Msg::Term(Event::Mouse(m)) => match m.kind {
                MouseEventKind::ScrollUp => self.scroll += 3,
                MouseEventKind::ScrollDown => self.scroll = self.scroll.saturating_sub(3),
                _ => {}
            },
            Msg::Term(Event::Resize(..)) => self.prev.clear(),
            _ => {}
        }
    }

    fn on_ev(&mut self, e: Ev) {
        match e {
            Ev::Waiting => {
                self.close_think();
                self.status = "waiting for model".into();
            }
            Ev::TextStart => {
                self.close_think();
                self.items.push(Item::streaming(Kind::Text(String::new())));
                self.status = "writing".into();
                self.last_cache = Instant::now();
            }
            Ev::Text(t) => {
                self.turn_chars += t.len();
                if let Some(Item { kind: Kind::Text(s), w, .. }) = self.items.last_mut() {
                    s.push_str(&t);
                    *w = 0;
                } else {
                    self.items.push(Item::streaming(Kind::Text(t)));
                }
            }
            Ev::Thinking => {
                self.open_think();
                self.status = "thinking".into();
                self.last_cache = Instant::now();
            }
            Ev::Reasoning(t) => {
                self.turn_chars += t.len();
                self.open_think();
                if let Some(Item { kind: Kind::Think { text, .. }, w, .. }) = self.items.last_mut() {
                    text.push_str(&t);
                    *w = 0;
                }
            }
            Ev::ToolGen(n) => {
                self.close_think();
                self.status = format!("writing {n} call");
                self.last_cache = Instant::now();
            }
            Ev::Tool { id, name, input } => {
                self.close_think();
                self.status = format!("{name} {}", tools::summary(&name, &input));
                self.items.push(Item::new(Kind::Tool { id, name, input, start: Instant::now(), tail: String::new(), done: None }));
            }
            Ev::ToolTail { id, text } => {
                if let Some(Item { kind: Kind::Tool { tail, .. }, .. }) = self.tool(&id) {
                    *tail = text;
                }
            }
            Ev::ToolOut { id, ok, out } => {
                if let Some(it) = self.tool(&id) {
                    if let Kind::Tool { done, .. } = &mut it.kind {
                        *done = Some((ok, out));
                    }
                    it.w = 0;
                }
                self.status = "thinking".into();
            }
            Ev::Ask(q, tx) => {
                self.status = "waiting for approval".into();
                self.ask = Some((q, tx));
            }
            Ev::Input(prompt, tx) => {
                self.status = "waiting for your input".into();
                self.set_aside = (std::mem::take(&mut self.input), self.cur);
                self.cur = 0;
                self.reply = Some((prompt, tx));
            }
            Ev::Stats(s) => self.stats = s,
            Ev::Session(id, history) => {
                self.session = id;
                if !history.is_empty() {
                    self.items.clear();
                    self.scroll = 0;
                    self.has_convo = true;
                    for (role, t) in history {
                        self.items.push(Item::new(match role {
                            "user" => Kind::User(t),
                            "assistant" => Kind::Text(t),
                            _ => Kind::Note(format!("● {t}")),
                        }));
                    }
                    self.note("resumed session");
                }
            }
            Ev::Providers(list) => {
                self.providers = list.clone();
                self.send(Cmd::Providers(list));
            }
            Ev::Models(list) => {
                self.models = list.iter().map(|m| (m.id.clone(), m.ctx)).collect();
                self.send(Cmd::SetModels(list));
            }
            Ev::Model(m) => {
                self.note(format!("model → {m}"));
                self.o.model = m;
            }
            Ev::Info(s) => self.note(s),
            Ev::Steered(t) => {
                self.close_think();
                self.items.push(Item::new(Kind::User(t)));
            }
            Ev::Error(s) => {
                self.close_think();
                self.items.push(Item::new(Kind::Error(s)));
            }
            Ev::Done => {
                self.close_think();
                self.running = false;
                self.ask = None;
                self.has_convo = true;
                self.pings = 0;
                self.last_cache = Instant::now();
                self.last_conn = Instant::now();
                // Everything waiting goes as one message: ctrl+enter messages
                // that missed the turn (it ended or was interrupted), then the queue.
                let mut batch = std::mem::take(&mut *self.steer.lock().unwrap());
                batch.extend(self.queue.drain(..));
                if !batch.is_empty() {
                    self.start(batch.join("\n\n"));
                }
            }
        }
    }

    /// Popup entries for the input: commands, then model or effort pickers.
    fn menu(&self) -> Vec<Entry> {
        if self.ask.is_some() || self.reply.is_some() || self.input.first() != Some(&'/') {
            return vec![];
        }
        let s: String = self.input.iter().collect();
        let entry = |label: String, desc: String, run| Entry { label, desc, run };
        if let Some(q) = s.strip_prefix("/model ").map(str::trim) {
            // One list across providers: plain names, the provider shown beside
            // each; picking a name finds its provider. A name two providers
            // offer keeps its prefix on the non-default one, to tell them apart.
            let q = q.to_lowercase();
            let bare = |id: &str| providers::split(id, &self.providers).1.to_string();
            let home = self.cfg.as_ref().map(|c| c.base_url.split("://").nth(1).unwrap_or(&c.base_url).split('/').next().unwrap_or("").to_string());
            let mut list: Vec<(String, &str, Option<u64>, bool)> = self
                .models
                .iter()
                .filter(|(id, _)| id.to_lowercase().contains(&q))
                .map(|(id, ctx)| {
                    let owner = providers::owner(id, &self.providers);
                    let b = bare(id);
                    let dup = owner != "default" && self.models.iter().any(|(o, _)| o != id && bare(o) == b);
                    (if dup { id.clone() } else { b }, owner, *ctx, *id == self.o.model)
                })
                .collect();
            list.sort_by(|a, b| (!a.3, a.0.to_lowercase()).cmp(&(!b.3, b.0.to_lowercase())));
            let mut m: Vec<Entry> = list
                .into_iter()
                .map(|(name, owner, ctx, cur)| {
                    let mut d = if owner == "default" { home.clone().filter(|h| !h.is_empty()).unwrap_or_else(|| "default".into()) } else { owner.to_string() };
                    if let Some(c) = ctx {
                        d += &format!(" · {} context", k(c));
                    }
                    if cur {
                        d += " · current";
                    }
                    entry(format!("/model {name}"), d, true)
                })
                .collect();
            m.sort_by_key(|e| e.label != format!("/model {q}"));
            return m;
        }
        if let Some(q) = s.strip_prefix("/resume ").map(|q| q.trim().to_lowercase()) {
            return self
                .sessions
                .iter()
                .filter(|x| x.title.to_lowercase().contains(&q) || x.id.contains(&q))
                .map(|x| {
                    let cur = if x.id == self.session { " · current" } else { "" };
                    entry(format!("/resume {}", x.id), format!("{}{cur} · {}", x.age, x.title), true)
                })
                .collect();
        }
        if let Some(q) = s.strip_prefix("/effort ").map(str::trim) {
            return EFFORTS
                .iter()
                .filter(|(e, _)| e.starts_with(q))
                .map(|(e, d)| entry(format!("/effort {e}"), d.to_string(), true))
                .collect();
        }
        if s.contains(char::is_whitespace) {
            return vec![];
        }
        COMMANDS
            .iter()
            .filter(|c| c.0.starts_with(&s[1..]))
            .map(|&(n, d, arg)| entry(format!("/{n}{}", if arg { " " } else { "" }), d.to_string(), !arg))
            .collect()
    }

    fn on_key(&mut self, k: KeyEvent) {
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        let alt = k.modifiers.contains(KeyModifiers::ALT);
        if let Some((_, tx)) = &self.ask {
            let a = match k.code {
                KeyCode::Char('y') | KeyCode::Enter => 'y',
                KeyCode::Char('a') | KeyCode::BackTab => 'a',
                KeyCode::Char('n') | KeyCode::Esc => 'n',
                KeyCode::Char('c') if ctrl => 'n',
                _ => return,
            };
            let _ = tx.send(a);
            self.ask = None;
            if a == 'a' {
                self.auto.store(true, Relaxed);
            }
            return;
        }
        if self.reply.is_some() {
            let answer = match k.code {
                KeyCode::Enter if !k.modifiers.intersects(KeyModifiers::SHIFT | KeyModifiers::ALT) => Some(Some(self.input.iter().collect())),
                KeyCode::Esc => Some(None),
                KeyCode::Char('c') if ctrl => Some(None),
                _ => None,
            };
            if let Some(a) = answer {
                if let Some((_, tx)) = self.reply.take() {
                    let _ = tx.send(a);
                }
                (self.input, self.cur) = std::mem::take(&mut self.set_aside);
                self.status = "running".into();
                return;
            }
        }
        self.prewarm();
        let menu = self.menu();
        if !menu.is_empty() {
            let sel = self.sel.min(menu.len() - 1);
            let e = &menu[sel];
            match k.code {
                KeyCode::Up => return self.sel = sel.saturating_sub(1),
                KeyCode::Down => return self.sel = (sel + 1).min(menu.len() - 1),
                KeyCode::Tab => return self.set_input(&e.label.clone()),
                KeyCode::Enter if !k.modifiers.intersects(KeyModifiers::SHIFT | KeyModifiers::ALT) => {
                    if !e.run {
                        return self.set_input(&e.label.clone());
                    }
                    let label = e.label.clone();
                    self.set_input("");
                    return self.submit(label);
                }
                KeyCode::Esc => return self.set_input(""),
                _ => {}
            }
        }
        let page = (terminal::size().map_or(24, |(_, h)| h as usize)).saturating_sub(8).max(1);
        match k.code {
            KeyCode::Char('c') if ctrl => {
                if self.running {
                    self.interrupt();
                } else if !self.input.is_empty() {
                    self.set_input("");
                } else {
                    self.quit = true;
                }
            }
            KeyCode::Char('d') if ctrl && self.input.is_empty() => self.quit = true,
            KeyCode::Char('l') if ctrl => self.prev.clear(),
            KeyCode::Char('o') if ctrl => {
                self.expand = !self.expand;
                for it in self.items.iter_mut().filter(|i| matches!(i.kind, Kind::Think { .. })) {
                    it.w = 0;
                }
            }
            // Keep running commands alive as background jobs; the turn goes on.
            KeyCode::Char('b') if ctrl && self.running => {
                self.detach.fetch_add(1, Relaxed);
            }
            KeyCode::Char('v') if ctrl => self.paste_image(),
            KeyCode::Esc if self.running => self.interrupt(),
            KeyCode::Esc => self.scroll = 0,
            KeyCode::BackTab => {
                self.auto.fetch_xor(true, Relaxed);
            }
            KeyCode::PageUp => self.scroll += page,
            KeyCode::PageDown => self.scroll = self.scroll.saturating_sub(page),
            KeyCode::Enter if k.modifiers.intersects(KeyModifiers::SHIFT | KeyModifiers::ALT) => self.insert('\n'),
            KeyCode::Char('j') if ctrl => self.insert('\n'),
            // Send now: the message joins the running turn at its next step,
            // and running commands move to the background so that is soon.
            KeyCode::Enter if ctrl && !matches!(self.input.first(), Some('/' | '!')) => self.send_now(),
            KeyCode::Enter => {
                let t = self.input.iter().collect::<String>().trim().to_string();
                if !t.is_empty() {
                    self.set_input("");
                    self.submit(t);
                }
            }
            KeyCode::Char('a') if ctrl => self.cur = 0,
            KeyCode::Char('e') if ctrl => self.cur = self.input.len(),
            KeyCode::Char('u') if ctrl => {
                self.input.drain(..self.cur);
                self.cur = 0;
            }
            KeyCode::Char('k') if ctrl => self.input.truncate(self.cur),
            KeyCode::Char('w') if ctrl => self.del_word(),
            KeyCode::Backspace if ctrl || alt => self.del_word(),
            KeyCode::Char(c) if !ctrl => self.insert(c),
            KeyCode::Backspace if self.cur > 0 => {
                self.cur -= 1;
                self.input.remove(self.cur);
                self.sel = 0;
            }
            KeyCode::Delete if self.cur < self.input.len() => {
                self.input.remove(self.cur);
            }
            KeyCode::Char('d') if ctrl && self.cur < self.input.len() => {
                self.input.remove(self.cur);
            }
            KeyCode::Left => self.cur = self.cur.saturating_sub(1),
            KeyCode::Right => self.cur = (self.cur + 1).min(self.input.len()),
            KeyCode::Home if self.input.is_empty() => self.scroll = usize::MAX / 2,
            KeyCode::End if self.input.is_empty() => self.scroll = 0,
            KeyCode::Home => self.cur = 0,
            KeyCode::End => self.cur = self.input.len(),
            KeyCode::Up => self.hist_move(-1),
            KeyCode::Down => self.hist_move(1),
            _ => {}
        }
    }

    fn insert(&mut self, c: char) {
        self.input.insert(self.cur, c);
        self.cur += 1;
        self.sel = 0;
        if c == ' ' && self.input.iter().collect::<String>() == "/resume " {
            self.sessions = crate::agent::list_sessions(&std::env::current_dir().unwrap_or_default());
        }
        if self.models.is_empty() && !self.models_asked && self.input.starts_with(&['/', 'm', 'o', 'd', 'e', 'l', ' ']) {
            self.models_asked = true;
            self.discover(true);
        }
    }

    fn set_input(&mut self, s: &str) {
        self.input = s.chars().collect();
        self.cur = self.input.len();
        self.sel = 0;
        if s == "/resume " {
            self.sessions = crate::agent::list_sessions(&std::env::current_dir().unwrap_or_default());
            if self.sessions.is_empty() {
                self.note("no saved sessions in this directory yet");
            }
        }
    }

    fn del_word(&mut self) {
        let mut i = self.cur;
        while i > 0 && self.input[i - 1].is_whitespace() {
            i -= 1;
        }
        while i > 0 && !self.input[i - 1].is_whitespace() {
            i -= 1;
        }
        self.input.drain(i..self.cur);
        self.cur = i;
    }

    fn hist_move(&mut self, d: isize) {
        if self.input.contains(&'\n') || self.hist.is_empty() {
            return;
        }
        let i = (self.hidx as isize + d).clamp(0, self.hist.len() as isize) as usize;
        if i == self.hidx {
            return;
        }
        if self.hidx == self.hist.len() {
            self.draft = self.input.iter().collect();
        }
        self.hidx = i;
        let s = if i == self.hist.len() { self.draft.clone() } else { self.hist[i].clone() };
        self.set_input(&s);
    }

    fn remember(&mut self, t: &str) {
        if self.hist.last().is_none_or(|l| l != t) {
            self.hist.push(t.to_string());
            let p = data_dir().join("history");
            if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(p) {
                let _ = writeln!(f, "{}", Value::from(t));
            }
        }
        self.hidx = self.hist.len();
    }

    fn submit(&mut self, t: String) {
        self.remember(&t);
        self.scroll = 0;
        if let Some(c) = t.strip_prefix('/') {
            return self.command(c);
        }
        if let Some(c) = t.strip_prefix('!').map(str::trim).filter(|c| !c.is_empty()) {
            if self.running {
                return self.note("busy; press esc to interrupt first");
            }
            self.items.push(Item::new(Kind::User(t.clone())));
            self.begin("running");
            return self.send(Cmd::Shell(c.to_string()));
        }
        if self.running {
            self.queue.push_back(t);
        } else {
            self.start(t);
        }
    }

    /// ctrl+enter: what you typed joins the queue and the whole queue goes
    /// now: into the running turn (a running command moves to the
    /// background, a generating model is interrupted), or at once when idle.
    fn send_now(&mut self) {
        let t = self.input.iter().collect::<String>().trim().to_string();
        if !t.is_empty() {
            self.set_input("");
            self.remember(&t);
            self.queue.push_back(t);
        }
        self.scroll = 0;
        if self.queue.is_empty() {
            return;
        }
        let batch: Vec<String> = self.queue.drain(..).collect();
        if !self.running {
            return self.start(batch.join("\n\n"));
        }
        self.steer.lock().unwrap().extend(batch);
        if self.items.iter().rev().take(50).any(Item::live) {
            self.detach.fetch_add(1, Relaxed);
        } else {
            self.interrupt();
        }
    }

    /// Messages waiting to go, shown just above the input.
    fn queued_rows(&self, w: usize) -> Vec<String> {
        let steer = self.steer.lock().map(|s| s.clone()).unwrap_or_default();
        let all: Vec<(&str, &String)> = steer.iter().map(|t| ("sending", t)).chain(self.queue.iter().map(|t| ("queued", t))).collect();
        let mut v: Vec<String> = all
            .iter()
            .take(4)
            .map(|(label, t)| {
                let line = trunc(t.lines().next().unwrap_or(""), w.saturating_sub(16));
                format!(" {DIM}↳ {label}: {line}{RST}")
            })
            .collect();
        if all.len() > 4 {
            v.push(format!(" {DIM}  +{} more{RST}", all.len() - 4));
        }
        if !self.queue.is_empty() && self.running {
            v.push(format!(" {DIM}  ctrl+enter sends {} now{RST}", if self.queue.len() == 1 { "it" } else { "them" }));
        }
        v
    }

    fn start(&mut self, t: String) {
        self.turn_chars = 0;
        self.items.push(Item::new(Kind::User(t.clone())));
        self.begin("thinking");
        self.send(Cmd::Prompt(t));
    }

    fn begin(&mut self, status: &str) {
        self.running = true;
        self.started = Instant::now();
        self.status = status.into();
    }

    fn interrupt(&mut self) {
        // Queued messages survive: they are usually the reason for the interrupt.
        self.cancel.store(true, Relaxed);
        self.status = "interrupting".into();
    }

    fn command(&mut self, c: &str) {
        let (name, arg) = c.split_once(' ').map_or((c, ""), |(a, b)| (a, b.trim()));
        match name {
            "help" | "?" => {
                for (n, d, _) in COMMANDS {
                    self.note(format!("/{n:<9} {d}"));
                }
                self.note(KEYS);
            }
            "exit" | "quit" | "q" => self.quit = true,
            "agents" => {
                for l in crate::team::list().lines() {
                    self.note(l.to_string());
                }
            }
            "mcp" => {
                for l in crate::mcp::status() {
                    self.note(l);
                }
            }
            _ if self.running => self.note("busy; press esc to interrupt first"),
            "clear" | "new" => {
                self.send(Cmd::Clear);
                self.items.clear();
                self.has_convo = false;
                self.note("new session");
            }
            "compact" => {
                self.begin("compacting");
                self.send(Cmd::Compact);
            }
            "fork" => self.send(Cmd::Fork),
            "model" if arg.is_empty() => self.note(format!("model: {} · type /model and a space to pick", self.o.model)),
            "model" => self.send(Cmd::Model(arg.into())),
            "effort" => match arg {
                "low" | "medium" | "high" | "xhigh" | "max" => {
                    self.o.effort = Some(arg.into());
                    self.send(Cmd::Effort(self.o.effort.clone()));
                }
                "default" | "" => {
                    self.o.effort = None;
                    self.send(Cmd::Effort(None));
                }
                _ => self.note("effort: low, medium, high, xhigh, max, or default"),
            },
            "fast" => {
                self.o.fast = !self.o.fast;
                self.send(Cmd::Fast(self.o.fast));
                self.note(if self.o.fast { "fast mode on (premium price; cache restarts)" } else { "fast mode off" });
            }
            "resume" if arg.is_empty() => self.set_input("/resume "),
            "resume" => {
                self.items.clear();
                self.send(Cmd::Resume(arg.into()));
            }
            "login" => self.login(),
            "providers" => {
                let lines: Vec<String> = self
                    .providers
                    .iter()
                    .map(|p| {
                        let n = self.models.iter().filter(|(id, _)| providers::owner(id, &self.providers) == p.name).count();
                        format!("{} · {} · {n} models", p.name, p.source)
                    })
                    .collect();
                if lines.is_empty() {
                    self.note("no providers found yet");
                }
                for l in lines {
                    self.note(l);
                }
            }
            _ => self.note(format!("unknown command /{name}; try /help")),
        }
    }

    /// Runs the cooked-mode login prompt on the main screen, then swaps the provider.
    fn login(&mut self) {
        self.paused.store(true, Relaxed);
        thread::sleep(Duration::from_millis(150));
        leave();
        let r = config::login();
        let _ = enter();
        self.prev.clear();
        self.paused.store(false, Relaxed);
        match r.map(|_| config::load()) {
            Ok(Some(c)) => {
                self.o.model = c.model.clone();
                self.o.anthropic = c.auth != Auth::OpenAI;
                self.cfg = Some(c.clone());
                self.send(Cmd::Config(c));
                self.discover(false);
                self.note("logged in");
            }
            Ok(None) => self.note("login saved, but the config could not be loaded"),
            Err(e) => self.items.push(Item::new(Kind::Error(e))),
        }
    }

    // ---- drawing ----

    fn draw(&mut self) {
        let (rows, (cx, cy)) = self.frame();
        let w = width();
        let mut o: Vec<u8> = Vec::with_capacity(16 << 10);
        let _ = queue!(o, BeginSynchronizedUpdate, cursor::Hide);
        if self.prev.len() != rows.len() {
            self.prev.clear();
            let _ = queue!(o, Clear(ClearType::All));
        }
        for (i, r) in rows.iter().enumerate() {
            if self.prev.get(i) == Some(r) {
                continue;
            }
            let _ = queue!(o, cursor::MoveTo(0, i as u16));
            o.extend_from_slice(r.as_bytes());
            // A full-width row leaves the cursor on its last cell; clearing would erase it.
            if vis(r) < w {
                let _ = queue!(o, Clear(ClearType::UntilNewLine));
            }
        }
        let _ = queue!(o, cursor::MoveTo(cx, cy), cursor::Show, EndSynchronizedUpdate);
        let mut out = std::io::stdout();
        let _ = out.write_all(&o);
        let _ = out.flush();
        self.prev = rows;
    }

    fn frame(&mut self) -> (Vec<String>, (u16, u16)) {
        let (w, h) = (width(), terminal::size().map_or(24, |(_, h)| h as usize).max(8));
        let (boxed, cr, cc) = self.input_box(w);
        let status = self.status_row(w);
        let footer = self.footer(w);
        let body = h.saturating_sub(3 + boxed.len());
        let mut view = self.viewport(w, body);
        let mut menu = self.menu_rows(w);
        if menu.is_empty() {
            menu = self.queued_rows(w);
        }
        let k = menu.len().min(view.len());
        let start = view.len() - k;
        for (j, m) in menu.into_iter().take(k).enumerate() {
            view[start + j] = m;
        }
        let mut rows = vec![self.header(w)];
        rows.extend(view);
        rows.push(status);
        let top = rows.len();
        rows.extend(boxed);
        rows.push(footer);
        rows.truncate(h);
        (rows, (cc.min(w - 1) as u16, (top + cr).min(h - 1) as u16))
    }

    fn header(&self, w: usize) -> String {
        let s = &self.stats;
        let mut tags = self.o.model.clone();
        if let Some(e) = &self.o.effort {
            tags += &format!(" · {e}");
        }
        if self.o.fast {
            tags += " · fast";
        }
        let right = format!(
            "ctx {}/{} · cache {}% · in {} cached {} out {} ",
            k(s.ctx),
            k(s.limit),
            s.hit,
            k(s.fresh),
            k(s.cached),
            k(s.out)
        );
        let right = trunc(&right, w.saturating_sub(10));
        let rest = trunc(&format!("  {tags}  {}", self.cwd), w.saturating_sub(vis(&right) + 8));
        let pad = w.saturating_sub(7 + vis(&rest) + vis(&right));
        format!("{ACCENT} ◆{RST}{BOLD} atom{RST}{DIM}{rest}{}{right}{RST}", " ".repeat(pad))
    }

    fn status_row(&self, w: usize) -> String {
        if !self.running {
            let mut parts = vec![];
            if !self.queue.is_empty() {
                parts.push(format!("{} queued", self.queue.len()));
            }
            if let n @ 1.. = crate::team::running() {
                parts.push(format!("{n} agent{} working", if n == 1 { "" } else { "s" }));
            }
            return if parts.is_empty() { String::new() } else { format!(" {DIM}{}{RST}", parts.join(" · ")) };
        }
        let el = self.started.elapsed();
        let f = SPIN[(el.as_millis() / 80) as usize % SPIN.len()];
        let live = self.items.iter().rev().take(50).filter(|i| i.live()).count();
        let team = match crate::team::running() {
            0 => String::new(),
            n => format!(" · {n} agent{} running", if n == 1 { "" } else { "s" }),
        };
        let mut st = if live > 1 { format!("{live} tools running") } else { self.status.clone() };
        // A silent model (no reasoning stream) still looks alive.
        const VERBS: [&str; 6] = ["thinking", "reading the context", "working it out", "weighing options", "drafting", "still thinking"];
        if matches!(st.as_str(), "waiting for model" | "thinking") && el.as_millis() > 1500 {
            st = VERBS[((el.as_millis() - 1500) / 2500) as usize % VERBS.len()].into();
        }
        let bash = self.items.iter().rev().take(50).any(|i| matches!(&i.kind, Kind::Tool { name, done: None, .. } if name == "bash"));
        let keys = match (self.steer.lock().map_or(0, |s| s.len()), bash) {
            (0, true) => "ctrl+b background · esc interrupt",
            (0, false) => "esc to interrupt",
            _ => "sending your message at the next step · esc interrupt",
        };
        let toks = match self.turn_chars / 4 {
            0 => String::new(),
            n => format!(" · ↓ {} tokens", k(n as u64)),
        };
        let st = trunc(&st, w.saturating_sub(11 + keys.len() + toks.len()));
        format!(" {ACCENT}{f}{RST} {st}… {DIM}{}s{toks}{team} · {keys}{RST}", el.as_secs())
    }

    fn footer(&self, w: usize) -> String {
        let (auto, astyle) = if self.auto.load(Relaxed) { ("⏵⏵ auto-accept on", ACCENT) } else { ("shift+tab: auto-accept", DIM) };
        let extra = if self.scroll > 0 { " · scrolled up · esc/end to follow".to_string() } else { " · / commands · pgup scroll".into() };
        let extra = trunc(&extra, w.saturating_sub(vis(auto) + 3));
        format!("  {astyle}{auto}{RST}{DIM}{extra}{RST}")
    }

    fn menu_rows(&self, w: usize) -> Vec<String> {
        let m = self.menu();
        let sel = self.sel.min(m.len().saturating_sub(1));
        // Show at most 10 entries, scrolled to keep the selection visible.
        let first = sel.saturating_sub(9);
        let lw = m.iter().map(|e| e.label.chars().count()).max().unwrap_or(0).min(40);
        m.iter()
            .enumerate()
            .skip(first)
            .take(10)
            .map(|(i, e)| {
                let t = trunc(&format!("  {:<lw$}  {}", e.label.trim_end(), e.desc), w.saturating_sub(1));
                let pad = " ".repeat(w.saturating_sub(1 + vis(&t)));
                if i == sel { format!("{REV}{t}{pad}{RST}") } else { format!("{DIM}{t}{RST}") }
            })
            .collect()
    }

    /// The bordered input box (or permission prompt) plus the caret's (row, col).
    fn input_box(&self, w: usize) -> (Vec<String>, usize, usize) {
        let inner = w.saturating_sub(4).max(4);
        let border = if self.ask.is_some() || self.reply.is_some() { YELLOW } else { DIM };
        let rule = "─".repeat(w.saturating_sub(2));
        let row = |styled: String, width: usize| {
            format!("{border}│{RST} {styled}{} {border}│{RST}", " ".repeat(inner.saturating_sub(width)))
        };
        let mut rows = vec![format!("{border}╭{rule}╮{RST}")];
        let caret;
        if let Some((q, _)) = &self.ask {
            let q = trunc(q, inner.saturating_sub(8));
            rows.push(row(format!("{BOLD}allow{RST} {q}?"), 7 + vis(&q)));
            let keys = trunc("(y)es · (n)o · (a)lways for this session", inner);
            rows.push(row(format!("{DIM}{keys}{RST}"), vis(&keys)));
            caret = (1, 2);
        } else if let Some((p, _)) = &self.reply {
            let p = trunc(p, inner);
            rows.push(row(format!("{BOLD}{p}{RST}"), vis(&p)));
            // Passwords show as dots; replies never reach the model or the transcript.
            let low = p.to_lowercase();
            let secret = ["password", "passphrase", "passwort", "pin:", "token:", "secret:"].iter().any(|w| low.contains(w));
            let chars: Vec<char> = if secret { vec!['•'; self.input.len()] } else { self.input.clone() };
            let from = self.cur.saturating_sub(inner.saturating_sub(3));
            let shown: String = chars[from..].iter().take(inner - 2).collect();
            rows.push(row(format!("{ACCENT}>{RST} {shown}"), 2 + vis(&shown)));
            let keys = trunc("enter answers · esc declines", inner);
            rows.push(row(format!("{DIM}{keys}{RST}"), vis(&keys)));
            caret = (2, 4 + self.cur - from);
        } else if self.input.is_empty() {
            let hint = trunc(if self.running { "type ahead; enter queues, ctrl+enter sends now" } else { "ask anything · / for commands" }, inner - 2);
            rows.push(row(format!("{ACCENT}>{RST} {DIM}{hint}{RST}"), 2 + vis(&hint)));
            caret = (1, 4);
        } else {
            let (lines, cr, cc) = wrap_input(&self.input, self.cur, inner - 2);
            let first = cr.saturating_sub(MAX_INPUT_ROWS - 1).min(lines.len().saturating_sub(MAX_INPUT_ROWS));
            for (i, l) in lines.iter().enumerate().skip(first).take(MAX_INPUT_ROWS) {
                let lead = if i == 0 { format!("{ACCENT}>{RST} ") } else { "  ".into() };
                rows.push(row(lead + l, 2 + vis(l)));
            }
            caret = (1 + cr - first, 4 + cc);
        }
        rows.push(format!("{border}╰{rule}╯{RST}"));
        (rows, caret.0, caret.1)
    }

    /// The visible transcript rows, re-rendering only items that changed.
    fn viewport(&mut self, w: usize, rows: usize) -> Vec<String> {
        // Reveal streamed text at an even pace: at least ~1500 B/s, and fast
        // enough to catch up with any backlog within ~200 ms.
        let dt = self.last_reveal.elapsed().as_secs_f64().min(0.1);
        self.last_reveal = Instant::now();
        for it in &mut self.items {
            let len = it.text_len();
            if it.shown < len {
                let step = (dt * 1500.0).max((len - it.shown) as f64 * dt / 0.2).ceil() as usize;
                it.shown = (it.shown + step.max(1)).min(len);
                it.w = 0;
            }
            if it.w != w || it.live() {
                it.lines = render(&it.kind, w, it.shown, self.expand);
                it.w = w;
            }
        }
        let total: usize = self.items.iter().map(|i| i.lines.len()).sum();
        // While scrolled up, keep the view still as output arrives.
        if self.scroll > 0 && total > self.last_total {
            self.scroll += total - self.last_total;
        }
        self.last_total = total;
        self.scroll = self.scroll.min(total.saturating_sub(rows));
        let end = total - self.scroll;
        let start = end.saturating_sub(rows);
        let mut out = Vec::with_capacity(rows);
        let mut at = 0;
        for it in &self.items {
            let n = it.lines.len();
            if at + n > start {
                for (j, l) in it.lines.iter().enumerate() {
                    if (start..end).contains(&(at + j)) {
                        out.push(l.clone());
                    }
                }
            }
            at += n;
            if at >= end {
                break;
            }
        }
        out.resize(rows, String::new());
        out
    }
}

fn upto(s: &str, n: usize) -> &str {
    let mut n = n.min(s.len());
    while !s.is_char_boundary(n) {
        n -= 1;
    }
    &s[..n]
}

fn render(k: &Kind, w: usize, shown: usize, expand: bool) -> Vec<String> {
    let tw = w.saturating_sub(2).max(1);
    let mut v = vec![];
    match k {
        Kind::Think { text, start, end } => {
            let secs = end.unwrap_or_else(Instant::now).duration_since(*start).as_secs_f32();
            let body = upto(text, shown).trim();
            let rows: Vec<String> = body.lines().filter(|l| !l.trim().is_empty()).flat_map(|l| wrap(l, tw.saturating_sub(2))).collect();
            match end {
                // Short silent thinking isn't worth a line.
                Some(_) if body.is_empty() && secs < 1.5 => return v,
                None => {
                    let f = SPIN[(start.elapsed().as_millis() / 80) as usize % SPIN.len()];
                    v.push(String::new());
                    v.push(format!("{ACCENT}✻{RST} {DIM}Thinking… {secs:.0}s {f}{RST}"));
                    for r in &rows[rows.len().saturating_sub(4)..] {
                        v.push(format!("  {DIM}\x1b[3m{r}"));
                    }
                }
                Some(_) => {
                    let hint = if body.is_empty() || expand { "" } else { " · ctrl+o to expand" };
                    v.push(String::new());
                    v.push(format!("{DIM}✻ Thought for {secs:.0}s{hint}{RST}"));
                    if expand {
                        for r in &rows {
                            v.push(format!("  {DIM}\x1b[3m{r}"));
                        }
                    }
                }
            }
        }
        Kind::User(t) => {
            v.push(String::new());
            for (i, r) in t.lines().flat_map(|l| wrap(l, tw)).enumerate() {
                v.push(format!("{}{r}", if i == 0 { format!("{ACCENT}❯{RST} ") } else { "  ".into() }));
            }
        }
        Kind::Text(t) => {
            v.push(String::new());
            let mut code = false;
            for l in upto(t, shown).trim_end_matches('\n').split('\n') {
                for r in wrap(&md(l, &mut code), tw) {
                    let lead = if v.len() == 1 { format!("{BOLD}●{RST} ") } else { "  ".into() };
                    v.push(lead + &r);
                }
            }
        }
        Kind::Tool { name, input, start, tail, done, .. } => {
            v.push(String::new());
            v.extend(tool_lines(name, input, *start, tail, done.as_ref(), w));
        }
        Kind::Note(s) => {
            for r in s.lines().flat_map(|l| wrap(l, tw)) {
                v.push(format!("  {DIM}{r}"));
            }
        }
        Kind::Error(s) => {
            for r in s.lines().take(20).flat_map(|l| wrap(l, tw.saturating_sub(2))) {
                v.push(format!("  {RED}✗ {r}"));
            }
        }
    }
    v
}

fn tool_lines(name: &str, input: &Value, start: Instant, tail: &str, done: Option<&(bool, String)>, w: usize) -> Vec<String> {
    let mut title: Vec<char> = name.chars().collect();
    if let Some(c) = title.first_mut() {
        *c = c.to_ascii_uppercase();
    }
    let title: String = title.into_iter().collect();
    let arg = trunc(&tools::summary(name, input), w.saturating_sub(title.len() + 12));
    let head = match done {
        None => {
            let el = start.elapsed();
            let f = SPIN[(el.as_millis() / 80) as usize % SPIN.len()];
            format!("{ACCENT}{f}{RST} {BOLD}{title}{RST}({arg}) {DIM}{}s{RST}", el.as_secs())
        }
        Some((ok, _)) => format!("{}●{RST} {BOLD}{title}{RST}({arg})", if *ok { GREEN } else { RED }),
    };
    let lw = w.saturating_sub(8);
    let mut body = vec![];
    match done {
        None => body.extend(tail.lines().map(|l| format!("{DIM}{}", trunc(l, lw)))),
        Some((true, _)) if name == "edit" => {
            for (sign, col, key) in [("-", RED, "old_string"), ("+", GREEN, "new_string")] {
                let lines: Vec<&str> = input[key].as_str().unwrap_or("").lines().collect();
                for l in lines.iter().take(6) {
                    body.push(format!("{col}{sign} {}", trunc(l, lw)));
                }
                if lines.len() > 6 {
                    body.push(format!("{DIM}  … +{} lines", lines.len() - 6));
                }
            }
        }
        Some((true, out)) if name == "read" => {
            let n = out.lines().filter(|l| !l.starts_with("[lines ")).count();
            body.push(format!("{DIM}{}", if out.starts_with('(') { trunc(out, lw) } else { format!("{n} lines") }));
        }
        Some((ok, out)) => {
            let col = if *ok { DIM } else { RED };
            let lines: Vec<&str> = out.lines().collect();
            for l in lines.iter().take(4) {
                body.push(format!("{col}{}", trunc(l, lw)));
            }
            if lines.len() > 4 {
                body.push(format!("{DIM}… +{} lines", lines.len() - 4));
            }
        }
    }
    let mut v = vec![head];
    for (i, b) in body.into_iter().enumerate() {
        v.push(format!("{DIM}{}{RST}{b}{RST}", if i == 0 { "  ⎿  " } else { "     " }));
    }
    v
}

fn width() -> usize {
    terminal::size().map_or(80, |(w, _)| w as usize).max(20)
}

fn k(n: u64) -> String {
    match n {
        1_000_000.. => format!("{:.1}M", n as f64 / 1e6),
        1000.. => format!("{}k", n / 1000),
        _ => n.to_string(),
    }
}

fn cw(c: char) -> usize {
    c.width().unwrap_or(0)
}

/// Display width, ignoring ANSI escape sequences.
fn vis(s: &str) -> usize {
    let (mut n, mut esc) = (0, false);
    for c in s.chars() {
        if esc {
            esc = !c.is_ascii_alphabetic();
        } else if c == '\x1b' {
            esc = true;
        } else {
            n += cw(c);
        }
    }
    n
}

/// First line of plain text cut to `w` columns, ending in "…" when shortened.
fn trunc(s: &str, w: usize) -> String {
    let s = s.replace('\t', "    ");
    let s: String = s.lines().next().unwrap_or("").chars().filter(|c| !c.is_control()).collect();
    if vis(&s) <= w {
        return s;
    }
    let (mut o, mut n) = (String::new(), 0);
    for c in s.chars() {
        if n + cw(c) + 1 > w {
            break;
        }
        n += cw(c);
        o.push(c);
    }
    o + "…"
}

/// Word-wrap a line that may contain ANSI styles; open styles carry over to
/// the next row and every row ends with a reset.
fn wrap(s: &str, w: usize) -> Vec<String> {
    let w = w.max(1);
    let mut rows = vec![];
    let (mut cur, mut n, mut active) = (String::new(), 0, String::new());
    let mut brk: Option<(usize, usize)> = None;
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        if c == '\x1b' {
            let mut seq = String::from(c);
            for d in it.by_ref() {
                seq.push(d);
                if d.is_ascii_alphabetic() {
                    break;
                }
            }
            if seq == RST { active.clear() } else { active.push_str(&seq) }
            cur.push_str(&seq);
            continue;
        }
        let c = if c == '\t' { ' ' } else { c };
        if c.is_control() {
            continue;
        }
        if n + cw(c) > w {
            match brk.take() {
                Some((b, bw)) => {
                    let rest = cur.split_off(b);
                    rows.push(format!("{cur}{RST}"));
                    cur = format!("{active}{rest}");
                    n -= bw;
                }
                None => {
                    rows.push(format!("{cur}{RST}"));
                    cur = active.clone();
                    n = 0;
                }
            }
        }
        cur.push(c);
        n += cw(c);
        if c == ' ' {
            brk = Some((cur.len(), n));
        }
    }
    rows.push(format!("{cur}{RST}"));
    rows
}

/// Input rows wrapped to `w` plus the caret's (row, column).
fn wrap_input(input: &[char], cur: usize, w: usize) -> (Vec<String>, usize, usize) {
    let mut rows = vec![String::new()];
    let (mut col, mut caret) = (0, (0, 0));
    for (i, &ch) in input.iter().enumerate() {
        let wch = if ch == '\n' { 0 } else { cw(ch) };
        if ch != '\n' && col + wch > w {
            rows.push(String::new());
            col = 0;
        }
        if i == cur {
            caret = (rows.len() - 1, col);
        }
        if ch == '\n' {
            rows.push(String::new());
            col = 0;
        } else {
            rows.last_mut().unwrap().push(ch);
            col += wch;
        }
    }
    if cur == input.len() {
        if col >= w {
            rows.push(String::new());
            col = 0;
        }
        caret = (rows.len() - 1, col);
    }
    (rows, caret.0, caret.1)
}

/// Minimal line-based markdown: headings, bullets, **bold**, `code`, fences.
fn md(line: &str, code: &mut bool) -> String {
    let t = line.trim_start();
    if t.starts_with("```") {
        *code = !*code;
        return format!("{DIM}{line}{RST}");
    }
    if *code {
        return line.to_string();
    }
    if let Some(h) = t.strip_prefix('#') {
        let h = h.trim_start_matches('#');
        if h.starts_with(' ') {
            return format!("{BOLD}{}{RST}", h.trim_start());
        }
    }
    let indent = &line[..line.len() - t.len()];
    let (bullet, rest) = match t.strip_prefix("- ").or_else(|| t.strip_prefix("* ")) {
        Some(r) => ("• ", r),
        None => ("", t),
    };
    let mut o = format!("{indent}{bullet}");
    let (mut bold, mut tick) = (false, false);
    let mut it = rest.chars().peekable();
    while let Some(c) = it.next() {
        if c == '`' {
            tick = !tick;
            o.push_str(if tick { "\x1b[36m" } else { "\x1b[39m" });
        } else if !tick && c == '*' && it.peek() == Some(&'*') {
            it.next();
            bold = !bold;
            o.push_str(if bold { "\x1b[1m" } else { "\x1b[22m" });
        } else {
            o.push(c);
        }
    }
    if bold || tick {
        o.push_str(RST);
    }
    o
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn markdown() {
        let mut c = false;
        assert_eq!(md("## Title", &mut c), format!("{BOLD}Title{RST}"));
        assert_eq!(md("- a **b** `c`", &mut c), "• a \x1b[1mb\x1b[22m \x1b[36mc\x1b[39m");
        md("```rust", &mut c);
        assert!(c);
        assert_eq!(md("**not bold**", &mut c), "**not bold**");
    }

    #[test]
    fn wrapping() {
        assert_eq!(wrap("hello world foo", 11), vec![format!("hello {RST}"), format!("world foo{RST}")]);
        assert_eq!(wrap("abcdef", 4), vec![format!("abcd{RST}"), format!("ef{RST}")]);
        assert_eq!(wrap(&format!("{BOLD}ab cd{RST}"), 3), vec![format!("{BOLD}ab {RST}"), format!("{BOLD}cd{RST}{RST}")]);
        assert_eq!(vis(&format!("{RED}日本{RST}")), 4);
        assert_eq!(trunc("hello world", 6), "hello…");
        assert_eq!(wrap_input(&"ab\ncd".chars().collect::<Vec<_>>(), 4, 10), (vec!["ab".into(), "cd".into()], 1, 1));
    }
}
