use crate::Res;
use crate::api::{Api, Delta, INTERRUPTED, ModelInfo, Reply, result_text, splice};
use crate::config::{Auth, Config, data_dir, now_ms};
use crate::tools::{self, Ctx};
use serde_json::{Value, json};
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::Duration;

// Wording follows Anthropic's and OpenAI's agent prompting guides: scope
// and stop conditions instead of pressure, no blanket "verify" (newer
// models over-check), and effort, not prompt text, to control thinking.
const SYSTEM: &str = "You are atom, a coding agent in the user's terminal, working through tools.

Do what was asked, at the scope asked, end to end. Make routine judgment calls yourself; ask only when different readings would lead to materially different work or you are blocked on a decision that is the user's. If you think the ask is mistaken, say so in a sentence and proceed as asked.

Look before you reason: when the answer depends on the user's environment or on things that change (file contents, command output, installed versions, current docs), check it with a quick tool call instead of deliberating or guessing. Answer what you reliably know, like general knowledge, math and language questions, directly without tools. Work in short steps: get what the next step needs, act, look at the result, then decide the next step, rather than planning everything up front.

Explore in proportion to the task. Read what you need to change code safely, then act; don't survey the repo for a small fix. When choosing between approaches, pick one and commit unless new evidence contradicts it. Batch independent tool calls in parallel. Use search and fetch for docs and current information.

Match the existing style. Use edit for existing files, write for new ones. Check your change with the build or tests when that is cheap and relevant, and don't re-check what already passed. Don't stop while work you were asked for remains: diagnose errors and work through them. If something can't be finished, say what is missing and why.

Deleting data, force-pushing and rewriting history are irreversible, so do them only when asked.

Replies are read in a terminal: lead with the result, in plain sentences, short because you left out detail that wouldn't change what the reader does next. Cite code as path:line.";

const SUBAGENT: &str = "\n\nYou are a subagent: finish the delegated task on your own, then end with a concise report of what you found or changed, with paths, since only your final message is returned.";

/// The request for a compaction summary of `scope`.
fn compact_prompt(scope: &str) -> String {
    format!(
        "[atom: the context limit is near, so {scope} will now be replaced by your summary.]
Write the handoff summary that replaces it. You will continue from it with no other memory of that part, so make it complete and exact. Do not call tools. The user's own messages are kept verbatim separately, so don't copy them out. Use these sections:
## Goal: what the user wants, with every constraint and preference.
## Done: each completed step and its result: files changed and how, commands run and their outcomes, facts established, what was verified. Nothing listed here gets redone.
## Current state: what is in progress, open problems, errors not yet fixed.
## Next: the exact next steps.
## Key facts: paths, names, commands, values, error messages, and decisions with their reasons.
If an earlier summary is present, carry over everything in it that still holds. Output only the summary."
    )
}

const CONTINUE: &str = "Continue the task from where you left off; don't redo what the summary lists as done.";

pub enum Cmd {
    Prompt(String),
    Compact,
    Clear,
    Model(String),
    Effort(Option<String>),
    Fast(bool),
    Config(Config),
    /// Keep the prompt cache warm while idle.
    Ping,
    /// Open the connection; with `true`, also re-warm the cache.
    Warm(bool),
    /// Models discovered by the UI's background lookup.
    SetModels(Vec<ModelInfo>),
    /// A command the user ran with `!`; its output joins the next turn.
    Shell(String),
    /// Switch to a saved session by id.
    Resume(String),
}

pub enum Ev {
    TextStart,
    Text(String),
    Thinking,
    /// Streamed reasoning text.
    Reasoning(String),
    /// A request went out; nothing has streamed back yet.
    Waiting,
    ToolGen(String),
    Tool { id: String, name: String, input: Value },
    ToolTail { id: String, text: String },
    ToolOut { id: String, ok: bool, out: String },
    /// Permission request; answer 'y', 'n' or 'a' (always).
    Ask(String, mpsc::Sender<char>),
    Stats(Stats),
    Info(String),
    Error(String),
    /// Discovered models.
    Models(Vec<ModelInfo>),
    /// The active model changed (alias resolved).
    Model(String),
    /// Now in session `id` (after a resume or clear), with its history.
    Session(String, Vec<(&'static str, String)>),
    /// A ctrl+enter message joined the running turn.
    Steered(String),
    Done,
}

pub struct SessionInfo {
    pub id: String,
    pub title: String,
    pub age: String,
}

/// Saved sessions for `cwd`, newest first.
pub fn list_sessions(cwd: &Path) -> Vec<SessionInfo> {
    let root = data_dir().join("sessions");
    let cwd = cwd.to_string_lossy();
    let now = std::time::SystemTime::now();
    let mut v: Vec<(std::time::SystemTime, SessionInfo)> = fs::read_dir(&root)
        .into_iter()
        .flatten()
        .filter_map(|e| {
            let d = e.ok()?.path();
            let when = fs::metadata(d.join("state.json")).ok()?.modified().ok()?;
            if fs::read_to_string(d.join("cwd")).ok()? != cwd {
                return None;
            }
            // Linked to another harness: listed through its original file instead.
            if d.join("origin").exists() {
                return None;
            }
            let id = d.file_name()?.to_str()?.to_string();
            Some((when, SessionInfo { id, title: session_title(&d), age: age(now, when) }))
        })
        .collect();
    // Sessions of other harnesses in this directory can be continued too.
    for f in crate::interop::list(Path::new(&*cwd)) {
        let tag = crate::interop::harness(f.kind).to_lowercase();
        let info = SessionInfo { id: format!("{}:{}", f.kind, f.id), title: format!("[{tag}] {}", f.title), age: age(now, f.when) };
        v.push((f.when, info));
    }
    v.sort_by(|a, b| b.0.cmp(&a.0));
    v.into_iter().take(60).map(|(_, s)| s).collect()
}

fn age(now: std::time::SystemTime, when: std::time::SystemTime) -> String {
    let secs = now.duration_since(when).map_or(0, |t| t.as_secs());
    match secs {
        0..60 => "now".into(),
        60..3600 => format!("{}m ago", secs / 60),
        3600..86_400 => format!("{}h ago", secs / 3600),
        _ => format!("{}d ago", secs / 86_400),
    }
}

/// The saved title, or the first user line of the transcript for older sessions.
fn session_title(d: &Path) -> String {
    if let Ok(t) = fs::read_to_string(d.join("title")) {
        return t.trim().to_string();
    }
    let mut head = vec![0u8; 4096];
    let n = File::open(d.join("transcript.md")).and_then(|mut f| std::io::Read::read(&mut f, &mut head)).unwrap_or(0);
    let head = String::from_utf8_lossy(&head[..n]);
    head.split("## user\n")
        .nth(1)
        .and_then(|t| t.lines().find(|l| !l.trim().is_empty() && !l.starts_with('[')))
        .map_or("(untitled)".into(), |l| l.chars().take(80).collect())
}

#[derive(Clone, Copy, Default)]
pub struct Stats {
    pub ctx: u64,
    pub limit: u64,
    /// Share of the last prompt served from cache, in percent.
    pub hit: u64,
    /// Session totals: uncached input (incl. cache writes), cached input, output.
    pub fresh: u64,
    pub cached: u64,
    pub out: u64,
}

type Emit<'a> = &'a mut dyn FnMut(Ev);

enum Job {
    Tail(usize, String),
    Done(usize, bool, String),
}

/// Runs the tool calls of one response: read/bash calls overlap, write/edit
/// run alone and in order. Safe calls start while the response still streams.
struct Exec {
    tx: mpsc::Sender<Job>,
    rx: mpsc::Receiver<Job>,
    ctx: Ctx,
    cancel: Arc<AtomicBool>,
    auto: Arc<AtomicBool>,
    ids: Vec<String>,
    results: Vec<Option<(bool, String)>>,
    pending: usize,
    /// Still starting calls early; off after the first call that must wait.
    early: bool,
    /// Config for `task` subagents (None inside a subagent: no nesting).
    sub: Option<Config>,
}

impl Exec {
    fn new(ctx: Ctx, cancel: Arc<AtomicBool>, auto: Arc<AtomicBool>, sub: Option<Config>) -> Self {
        let (tx, rx) = mpsc::channel();
        Exec { tx, rx, ctx, cancel, auto, ids: vec![], results: vec![], pending: 0, early: true, sub }
    }

    fn started(&self, id: &str) -> bool {
        self.ids.iter().any(|x| x == id)
    }

    fn spawn(&mut self, b: &Value, emit: Emit) {
        let id = b["id"].as_str().unwrap_or("").to_string();
        let name = b["name"].as_str().unwrap_or("").to_string();
        let input = b["input"].clone();
        emit(Ev::Tool { id: id.clone(), name: name.clone(), input: input.clone() });
        let i = self.ids.len();
        self.ids.push(id);
        self.results.push(None);
        self.pending += 1;
        let (tx, ctx, cancel, auto) = (self.tx.clone(), self.ctx.clone(), self.cancel.clone(), self.auto.clone());
        let sub = self.sub.clone().filter(|_| name == "task");
        thread::spawn(move || {
            let t = tx.clone();
            let tail = move |s| {
                let _ = t.send(Job::Tail(i, s));
            };
            let (ok, out) = match sub {
                Some(cfg) => subagent(cfg, input["prompt"].as_str().unwrap_or(""), ctx, cancel, auto, &tail),
                None => tools::run(&name, &input, &ctx, &cancel, &tail),
            };
            let _ = tx.send(Job::Done(i, ok, out));
        });
    }

    /// A tool call finished streaming: start it now if that's safe.
    fn offer(&mut self, b: &Value, emit: Emit) {
        let name = b["name"].as_str().unwrap_or("");
        let safe = !tools::barrier(name) && (!tools::needs_ok(name, &b["input"]) || self.auto.load(Relaxed));
        if self.early && safe && b["input"].get("_invalid_json").is_none() {
            self.spawn(b, emit);
        } else {
            self.early = false;
        }
    }

    /// Forward progress and results; with `wait`, until every call is done.
    fn pump(&mut self, emit: Emit, wait: bool) {
        loop {
            let j = if !wait {
                self.rx.try_recv().ok()
            } else if self.pending > 0 {
                self.rx.recv().ok()
            } else {
                None
            };
            let Some(j) = j else { return };
            match j {
                Job::Tail(i, text) => emit(Ev::ToolTail { id: self.ids[i].clone(), text }),
                Job::Done(i, ok, out) => {
                    self.pending -= 1;
                    let shown = crate::media::describe(&out).unwrap_or_else(|| out.clone());
                    emit(Ev::ToolOut { id: self.ids[i].clone(), ok, out: shown });
                    self.results[i] = Some((ok, out));
                }
            }
        }
    }

    fn result(&mut self, id: &str) -> Option<(bool, String)> {
        let i = self.ids.iter().position(|x| x == id)?;
        self.results[i].take()
    }
}

pub struct Agent {
    pub api: Api,
    pub cancel: Arc<AtomicBool>,
    pub auto: Arc<AtomicBool>,
    system: String,
    tools: Value,
    /// Append-only between compactions: never edited, so the prompt cache
    /// and thinking-block signatures stay valid.
    msgs: Vec<Value>,
    summary: Option<String>,
    root: PathBuf,
    dir: PathBuf,
    log: Option<File>,
    tctx: Ctx,
    stats: Stats,
    ping_off: bool,
    models: Vec<ModelInfo>,
    /// A `task` subagent: no session files, no permission prompts.
    sub: bool,
    /// The last turn was interrupted; tell the model with the next message.
    interrupted: bool,
    /// Messages sent with ctrl+enter, delivered at the turn's next step.
    pub steer: Arc<Mutex<Vec<String>>>,
    /// MCP tool-set generation in `tools`, and the servers' instructions.
    mcp: Option<u64>,
    mcp_note: String,
    /// Messages trim() dropped before a compaction, for its carried-over parts.
    trimmed: Vec<Value>,
    /// A Claude Code / Codex session this one continues; new turns are
    /// appended back to its file on every save.
    origin: Option<Value>,
}

impl Agent {
    pub fn new(cfg: Config, resume: bool, auto: Arc<AtomicBool>, cancel: Arc<AtomicBool>) -> Res<Self> {
        let cwd = std::env::current_dir().map_err(|e| e.to_string())?;
        let tools = tools::defs(cfg.eager, true);
        let stats = Stats { limit: cfg.compact_at, ..Stats::default() };
        let search_key = cfg.search_key.clone();
        let mut a = Agent {
            api: Api::new(cfg),
            cancel,
            auto,
            system: String::new(),
            tools,
            msgs: vec![],
            summary: None,
            root: data_dir().join("sessions"),
            dir: PathBuf::new(),
            log: None,
            tctx: Ctx::new(cwd),
            stats,
            ping_off: false,
            models: vec![],
            sub: false,
            interrupted: false,
            steer: Arc::default(),
            mcp: None,
            mcp_note: String::new(),
            trimmed: vec![],
            origin: None,
        };
        a.tctx.search_key = search_key;
        crate::mcp::start(&a.tctx.cwd);
        match resume.then(|| a.latest()).flatten() {
            Some(d) => a.load(d)?,
            None => a.fresh()?,
        }
        Ok(a)
    }

    /// A throwaway agent for one `task`: shares the parent's tool context.
    fn ephemeral(cfg: Config, tctx: Ctx, auto: Arc<AtomicBool>, cancel: Arc<AtomicBool>) -> Self {
        let stats = Stats { limit: cfg.compact_at, ..Stats::default() };
        Agent {
            tools: tools::defs(cfg.eager, false),
            api: Api::new(cfg),
            cancel,
            auto,
            system: build_system(&tctx.cwd, &tctx.spill) + SUBAGENT,
            msgs: vec![],
            summary: None,
            root: PathBuf::new(),
            dir: tctx.spill.clone(),
            log: None,
            tctx,
            stats,
            ping_off: true,
            models: vec![],
            sub: true,
            interrupted: false,
            steer: Arc::default(),
            mcp: None,
            mcp_note: String::new(),
            trimmed: vec![],
            origin: None,
        }
    }

    pub fn stats(&self) -> Stats {
        Stats { limit: self.api.cfg.compact_at, ..self.stats }
    }

    /// Earlier conversation for display after a resume: (role, text).
    pub fn history(&self) -> Vec<(&'static str, String)> {
        let mut v = vec![];
        for m in &self.msgs {
            let user = m["role"] == "user";
            for b in m["content"].as_array().into_iter().flatten() {
                match b["type"].as_str().unwrap_or("") {
                    "text" => v.push((if user { "user" } else { "assistant" }, b["text"].as_str().unwrap_or("").to_string())),
                    "tool_use" => {
                        let n = b["name"].as_str().unwrap_or("");
                        v.push(("tool", format!("{n}({})", tools::summary(n, &b["input"]))));
                    }
                    _ => {}
                }
            }
        }
        v
    }

    fn fresh(&mut self) -> Res<()> {
        self.dir = self.root.join(now_ms().to_string());
        fs::create_dir_all(&self.dir).map_err(|e| format!("{}: {e}", self.dir.display()))?;
        fs::write(self.dir.join("cwd"), self.tctx.cwd.to_string_lossy().as_bytes()).map_err(|e| e.to_string())?;
        self.system = build_system(&self.tctx.cwd, &self.dir.join("scratch"));
        self.msgs.clear();
        self.summary = None;
        self.origin = None;
        self.stats = Stats::default();
        self.open_log();
        Ok(())
    }

    /// Continue another harness's session (`claude:<id>`, `opencode:<id>`, …)
    /// in a new atom session linked to the original file.
    fn import(&mut self, id: &str, emit: Emit) {
        let Some(f) = crate::interop::list(&self.tctx.cwd).into_iter().find(|f| format!("{}:{}", f.kind, f.id) == id) else {
            return emit(Ev::Error(format!("no session {id} in this directory")));
        };
        // Leave room: keep the imported part to about half the compaction budget.
        let budget = (self.api.cfg.compact_at as usize * 4) / 2;
        let imp = match crate::interop::import(&f, budget) {
            Ok(i) => i,
            Err(e) => return emit(Ev::Error(format!("import failed: {e}"))),
        };
        if let Err(e) = self.fresh() {
            return emit(Ev::Error(e));
        }
        let mut origin = imp.origin;
        origin["exported"] = imp.msgs.len().into();
        let _ = fs::write(self.dir.join("origin"), f.path.to_string_lossy().as_bytes());
        let _ = fs::write(self.dir.join("title"), &imp.title);
        self.msgs = imp.msgs;
        self.origin = Some(origin);
        self.stats.ctx = (self.system.len() + imp.chars) as u64 / 4;
        self.save();
        emit(Ev::Session(self.session_id(), self.history()));
        emit(Ev::Stats(self.stats()));
        let tag = crate::interop::harness(f.kind);
        emit(Ev::Info(format!("continuing a {tag} session; new turns are also written back to {}", f.path.display())));
    }

    fn latest(&self) -> Option<PathBuf> {
        let mut ids: Vec<u64> = fs::read_dir(&self.root)
            .ok()?
            .filter_map(|e| e.ok()?.file_name().to_str()?.parse().ok())
            .collect();
        ids.sort_unstable_by(|a, b| b.cmp(a));
        let cwd = self.tctx.cwd.to_string_lossy();
        ids.into_iter()
            .map(|id| self.root.join(id.to_string()))
            .find(|d| d.join("state.json").exists() && fs::read_to_string(d.join("cwd")).is_ok_and(|c| c == cwd))
    }

    /// Switch to another saved session of this directory.
    pub fn resume(&mut self, id: &str, emit: Emit) {
        if id.contains(':') {
            self.save();
            return self.import(id, emit);
        }
        let dir = self.root.join(id);
        if !dir.join("state.json").exists() {
            return emit(Ev::Error(format!("no saved session {id}")));
        }
        self.save();
        match self.load(dir) {
            Ok(()) => {
                emit(Ev::Session(id.to_string(), self.history()));
                emit(Ev::Stats(self.stats()));
            }
            Err(e) => emit(Ev::Error(format!("resume failed: {e}"))),
        }
    }

    pub fn session_id(&self) -> String {
        self.dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
    }

    fn load(&mut self, dir: PathBuf) -> Res<()> {
        let s = fs::read_to_string(dir.join("state.json")).map_err(|e| e.to_string())?;
        let mut v: Value = serde_json::from_str(&s).map_err(|e| e.to_string())?;
        // Reuse the original system prompt: changing it would invalidate
        // the cache and every replayed thinking block.
        self.system = v["system"].as_str().unwrap_or_default().to_string();
        self.summary = v["summary"].as_str().map(String::from);
        self.origin = Some(v["origin"].take()).filter(|o| o.is_object());
        self.stats = Stats { ctx: v["ctx"].as_u64().unwrap_or(0), ..Stats::default() };
        self.msgs = match v["msgs"].take() {
            Value::Array(a) => a,
            _ => vec![],
        };
        self.dir = dir;
        self.open_log();
        Ok(())
    }

    fn open_log(&mut self) {
        // The scratchpad: spilled output, command logs, fetched files, the model's notes.
        self.tctx.spill = self.dir.join("scratch");
        let _ = fs::create_dir_all(&self.tctx.spill);
        self.tctx.forget();
        self.api.reset_thread();
        self.api.cache_key = self.dir.file_name().map(|n| format!("atom-{}", n.to_string_lossy())).unwrap_or_default();
        self.log = OpenOptions::new().create(true).append(true).open(self.transcript()).ok();
    }

    fn transcript(&self) -> PathBuf {
        self.dir.join("transcript.md")
    }

    fn save(&mut self) {
        if self.sub {
            return;
        }
        // Linked session: append the new turns to the other harness's file.
        if let Some(o) = self.origin.as_mut() {
            let model = format!("atom/{}", self.api.cfg.model);
            if let Err(e) = crate::interop::export(o, &self.msgs, &model) {
                if let Some(f) = self.log.as_mut() {
                    let _ = writeln!(f, "\n[write-back failed: {e}]");
                }
            }
        }
        let head = json!({"system": self.system, "summary": self.summary, "ctx": self.stats.ctx, "origin": self.origin});
        let tmp = self.dir.join("state.json.tmp");
        if fs::write(&tmp, splice(head, "msgs", &self.msgs)).is_ok() {
            let _ = fs::rename(tmp, self.dir.join("state.json"));
        }
    }

    /// Human-readable, append-only record of everything, including what a
    /// compaction drops. The summary points the model here.
    fn record(&mut self, m: &Value) {
        let Some(f) = self.log.as_mut() else { return };
        let mut s = format!("\n## {}\n", m["role"].as_str().unwrap_or("?"));
        for b in m["content"].as_array().into_iter().flatten() {
            match b["type"].as_str().unwrap_or("") {
                "text" => s += &format!("{}\n", b["text"].as_str().unwrap_or("")),
                "tool_use" => s += &format!("\n[tool_use {} {}] {}\n", b["name"].as_str().unwrap_or(""), b["id"].as_str().unwrap_or(""), b["input"]),
                "tool_result" => {
                    let err = if b["is_error"] == true { " error" } else { "" };
                    s += &format!("\n[tool_result {}{err}]\n{}\n", b["tool_use_id"].as_str().unwrap_or(""), result_text(&b["content"]));
                }
                _ => {}
            }
        }
        let _ = f.write_all(s.as_bytes());
    }

    fn push(&mut self, role: &str, mut blocks: Vec<Value>) {
        if role == "user" && !self.sub {
            // Announce finished background jobs so the model needn't poll.
            blocks.extend(tools::finished_jobs().into_iter().map(text));
        }
        if role == "user" {
            if let Some(s) = self.summary.take() {
                let note = format!(
                    "<summary>\n{s}\n</summary>\nThe conversation was compacted; the summary above covers the earlier work. The full transcript is at {} (read or rg it for exact details).",
                    self.transcript().display()
                );
                blocks.insert(0, text(note));
            }
        }
        let m = json!({"role": role, "content": blocks});
        self.record(&m);
        match self.msgs.last_mut() {
            // After an interrupt the last message can be an unsent user one: extend it.
            Some(last) if role == "user" && last["role"] == "user" => {
                if let (Some(a), Value::Array(b)) = (last["content"].as_array_mut(), m["content"].clone()) {
                    a.extend(b);
                }
            }
            _ => self.msgs.push(m),
        }
    }

    pub fn turn(&mut self, prompt: String, emit: Emit) {
        self.cancel.store(false, Relaxed);
        if self.stats.ctx > self.api.cfg.compact_at {
            self.compact(emit);
        }
        // The first prompt names the session in /resume.
        let title = self.dir.join("title");
        if !self.sub && !title.exists() {
            let _ = fs::write(title, prompt.lines().next().unwrap_or("").chars().take(80).collect::<String>());
        }
        let blocks = self.attach(prompt, emit);
        self.push("user", blocks);
        if !self.cancel.load(Relaxed) {
            self.run(emit);
        }
        self.save();
        emit(Ev::Done);
        // Compact now, while the user reads the reply, not after their next Enter.
        if !self.sub && self.stats.ctx > self.api.cfg.compact_at && !self.cancel.load(Relaxed) {
            self.compact(emit);
        }
    }

    /// The prompt plus any image/PDF it mentions (dropped files paste as
    /// paths). Goes through `read`, so PDFs arrive as cheap text when possible.
    fn attach(&mut self, prompt: String, emit: Emit) -> Vec<Value> {
        let mut blocks = vec![];
        for (p, _) in crate::media::mentioned(&prompt, &self.tctx.cwd) {
            let (ok, out) = tools::run("read", &json!({"path": p}), &self.tctx, &self.cancel, &|_| {});
            if !ok {
                emit(Ev::Error(out));
                continue;
            }
            emit(Ev::Info(crate::media::describe(&out).unwrap_or_else(|| format!("attached {} as text", p.display()))));
            match crate::media::tool_content(out) {
                Value::Array(parts) => blocks.extend(parts.into_iter().skip(1)),
                v => blocks.push(text(format!("[contents of {}]\n{}", p.display(), v.as_str().unwrap_or("")))),
            }
        }
        blocks.insert(0, text(prompt));
        if std::mem::take(&mut self.interrupted) {
            blocks.insert(0, text("[The user interrupted your previous turn. Follow their new message; don't resume or retry what was interrupted unless they ask.]".into()));
        }
        blocks
    }

    pub fn compact_now(&mut self, emit: Emit) {
        self.cancel.store(false, Relaxed);
        if self.msgs.is_empty() {
            emit(Ev::Info("nothing to compact".into()));
        } else {
            self.compact(emit);
        }
        emit(Ev::Done);
    }

    pub fn clear(&mut self) -> Res<()> {
        self.fresh()
    }

    pub fn ping(&mut self, emit: Emit) {
        if self.msgs.is_empty() || self.ping_off || self.api.cfg.auth == Auth::OpenAI {
            return;
        }
        let system = self.system.clone() + &self.mcp_note;
        if let Err(e) = self.api.ping(&system, &self.tools, &mut self.msgs) {
            self.ping_off = true;
            emit(Ev::Info(format!("cache keep-alive disabled: {e}")));
        }
    }

    pub fn set_models(&mut self, list: Vec<ModelInfo>, emit: Emit) {
        self.models = list;
        self.fit_context();
        emit(Ev::Stats(self.stats()));
    }

    /// MCP tools join the tool list (part of the cached prefix) before the
    /// first request, waiting briefly for servers still starting; servers
    /// that come up later join at a later turn.
    fn sync_mcp(&mut self, emit: Emit) {
        let first = self.mcp.is_none();
        if first && crate::mcp::starting() > 0 {
            emit(Ev::Info("waiting for MCP servers…".into()));
        }
        let generation = crate::mcp::wait(if first { Duration::from_secs(15) } else { Duration::ZERO });
        if self.mcp == Some(generation) {
            return;
        }
        self.mcp = Some(generation);
        let (defs, note) = crate::mcp::defs(self.api.cfg.eager);
        let mut t = tools::defs(self.api.cfg.eager, !self.sub);
        t.as_array_mut().unwrap().extend(defs);
        self.tools = t;
        self.mcp_note = note;
    }

    /// Take the ctrl+enter messages waiting for this turn.
    fn steered(&mut self, emit: Emit) -> Option<Vec<Value>> {
        let t = std::mem::take(&mut *self.steer.lock().unwrap()).join("\n\n");
        if t.is_empty() {
            return None;
        }
        emit(Ev::Steered(t.clone()));
        Some(self.attach(t, emit))
    }

    /// Handle that ctrl+b bumps to move running commands to the background.
    pub fn detach(&self) -> Arc<std::sync::atomic::AtomicU64> {
        self.tctx.detach.clone()
    }

    /// With no explicit context size, compact at 80% of the model's real
    /// window, but never later than the token-saving cap.
    fn fit_context(&mut self) {
        if !self.api.cfg.compact_auto {
            return;
        }
        let model = self.api.cfg.model.clone();
        let ctx = self.models.iter().find(|m| m.id == model).and_then(|m| m.ctx).or_else(|| self.api.ollama_ctx(&model));
        let cap = self.api.cfg.compact_cap;
        self.api.cfg.compact_at = ctx.map_or(cap, |c| (c * 4 / 5).min(cap));
    }

    /// Switch model; a partial name ("sonnet") picks the first match,
    /// which on Anthropic is the newest.
    pub fn set_model(&mut self, m: String, emit: Emit) {
        let id = match self.models.iter().find(|x| x.id == m).or_else(|| self.models.iter().find(|x| x.id.contains(&m))) {
            Some(x) => x.id.clone(),
            None => m,
        };
        self.api.cfg.model = id.clone();
        self.api.reset_thread();
        self.fit_context();
        emit(Ev::Model(id));
        emit(Ev::Stats(self.stats()));
    }

    pub fn set_config(&mut self, c: Config, emit: Emit) {
        let key = std::mem::take(&mut self.api.cache_key);
        self.tctx.search_key = c.search_key.clone();
        self.api = Api::new(c);
        self.api.cache_key = key;
        self.ping_off = false;
        self.fit_context();
        emit(Ev::Stats(self.stats()));
    }

    /// Run a command the user typed with `!` and keep its output for the
    /// next turn, so the model sees what the user saw.
    pub fn shell(&mut self, cmd: String, emit: Emit) {
        self.cancel.store(false, Relaxed);
        let id = format!("shell-{}", now_ms());
        let input = json!({"command": cmd});
        emit(Ev::Tool { id: id.clone(), name: "bash".into(), input: input.clone() });
        let tail = |_| {};
        let (ok, out) = tools::run("bash", &input, &self.tctx, &self.cancel, &tail);
        emit(Ev::ToolOut { id, ok, out: out.clone() });
        self.push("user", vec![text(format!("[I ran `{cmd}` myself. Output:]\n{out}"))]);
        self.save();
        emit(Ev::Done);
    }

    pub fn warm(&mut self, cache: bool, emit: Emit) {
        self.api.warm();
        if cache {
            self.ping(emit);
        }
    }

    fn call(&mut self, emit: Emit, mut ex: Option<&mut Exec>) -> Res<Reply> {
        let cancel = self.cancel.clone();
        let mut on = |d: Delta| {
            match d {
                Delta::TextStart => emit(Ev::TextStart),
                Delta::Text(t) => emit(Ev::Text(t)),
                Delta::Thinking => emit(Ev::Thinking),
                Delta::ThinkingText(t) => emit(Ev::Reasoning(t)),
                Delta::Tool(n) => emit(Ev::ToolGen(n)),
                // An empty Retry marks the start of a request.
                Delta::Retry(s) if s.is_empty() => emit(Ev::Waiting),
                Delta::Retry(s) => emit(Ev::Info(s)),
                Delta::ToolReady(b) => {
                    if let Some(x) = ex.as_deref_mut() {
                        x.offer(&b, &mut *emit);
                    }
                }
            }
            if let Some(x) = ex.as_deref_mut() {
                x.pump(&mut *emit, false);
            }
        };
        on(Delta::Retry(String::new()));
        let system = self.system.clone() + &self.mcp_note;
        let r = self.api.send(&system, &self.tools, &mut self.msgs, &cancel, &mut on)?;
        let u = r.usage;
        // Some OpenAI-compatible servers report no usage: estimate.
        self.stats.ctx = if u.prompt() > 0 {
            u.prompt() + u.output
        } else {
            (self.system.len() + serde_json::to_string(&self.msgs).map_or(0, |s| s.len())) as u64 / 4
        };
        self.stats.hit = u.cache_read * 100 / u.prompt().max(1);
        self.stats.fresh += u.input + u.cache_write;
        self.stats.cached += u.cache_read;
        self.stats.out += u.output;
        emit(Ev::Stats(self.stats()));
        Ok(r)
    }

    fn run(&mut self, emit: Emit) {
        // Identical failing calls in this turn, to break retry loops.
        let mut fails: std::collections::HashMap<String, u32> = Default::default();
        let mut overflowed = false;
        self.sync_mcp(emit);
        loop {
            let sub = (!self.sub).then(|| {
                let mut c = self.api.cfg.clone();
                if let Some(m) = c.subagent_model.clone() {
                    c.model = m;
                }
                c.keepalive_min = 0;
                c
            });
            let mut ex = Exec::new(self.tctx.clone(), self.cancel.clone(), self.auto.clone(), sub);
            let r = match self.call(emit, Some(&mut ex)) {
                Ok(r) => r,
                Err(e) => {
                    ex.pump(emit, true);
                    if e == INTERRUPTED {
                        self.interrupted = true;
                        return emit(Ev::Info("interrupted".into()));
                    }
                    // Past the model's real window, which the provider didn't
                    // report: learn it, compact what fits and carry on.
                    if !overflowed && overflow(&e) {
                        overflowed = true;
                        let window = window_in(&e).unwrap_or(self.stats.ctx).max(8_000);
                        self.api.cfg.compact_at = self.api.cfg.compact_at.min(window * 4 / 5);
                        emit(Ev::Info(format!("context window is ~{}k tokens; compacting", window / 1000)));
                        self.trim(window * 3 / 5);
                        if self.compact(emit) {
                            self.push("user", vec![text(CONTINUE.into())]);
                            emit(Ev::Stats(self.stats()));
                            continue;
                        }
                    }
                    return emit(Ev::Error(e));
                }
            };
            if r.stop == "refusal" {
                ex.pump(emit, true);
                return emit(Ev::Error("the model declined this request (refusal)".into()));
            }
            let calls: Vec<Value> = r.content.iter().filter(|b| b["type"] == "tool_use").cloned().collect();
            if !r.content.is_empty() {
                self.push("assistant", r.content);
            }
            match r.stop.as_str() {
                "max_tokens" if calls.is_empty() => return emit(Ev::Info("stopped: hit max_tokens".into())),
                "pause_turn" => continue,
                _ if calls.is_empty() => match self.steered(emit) {
                    Some(b) => {
                        self.push("user", b);
                        continue;
                    }
                    None => return,
                },
                _ => {}
            }
            let (mut halt, mut denied) = (false, vec![]);
            for c in &calls {
                let (id, name) = (c["id"].as_str().unwrap_or(""), c["name"].as_str().unwrap_or(""));
                if ex.started(id) {
                    continue;
                }
                if halt || self.cancel.load(Relaxed) {
                    break;
                }
                if tools::needs_ok(name, &c["input"]) && !self.auto.load(Relaxed) && self.sub {
                    denied.push(id.to_string());
                    continue;
                }
                if tools::needs_ok(name, &c["input"]) && !self.auto.load(Relaxed) {
                    let (tx, rx) = mpsc::channel();
                    emit(Ev::Ask(format!("{name}: {}", tools::summary(name, &c["input"])), tx));
                    let answer = loop {
                        match rx.recv_timeout(Duration::from_millis(50)) {
                            Ok(a) => break a,
                            Err(mpsc::RecvTimeoutError::Timeout) => ex.pump(emit, false),
                            Err(_) => break 'n',
                        }
                    };
                    match answer {
                        'y' => {}
                        'a' => self.auto.store(true, Relaxed),
                        _ => {
                            emit(Ev::Tool { id: id.into(), name: name.into(), input: c["input"].clone() });
                            emit(Ev::ToolOut { id: id.into(), ok: false, out: "denied".into() });
                            denied.push(id.to_string());
                            halt = true;
                            continue;
                        }
                    }
                }
                let barrier = tools::barrier(name);
                if barrier {
                    ex.pump(emit, true);
                }
                ex.spawn(c, emit);
                if barrier {
                    ex.pump(emit, true);
                }
            }
            ex.pump(emit, true);
            let results = calls
                .iter()
                .map(|c| {
                    let id = c["id"].as_str().unwrap_or("");
                    match ex.result(id) {
                        Some((false, mut out)) => {
                            let n = fails.entry(format!("{}{}", c["name"], c["input"])).or_default();
                            *n += 1;
                            if *n >= 3 {
                                out += "\n[This exact call has now failed 3 times. Change approach instead of retrying; if you're blocked, say so.]";
                            }
                            tool_result(id, out, true)
                        }
                        Some((ok, out)) => tool_result(id, out, !ok),
                        None if self.sub && denied.iter().any(|d| d == id) => tool_result(
                            id,
                            "Not permitted: subagents can only read, search and use job unless the user turns on auto-accept.".into(),
                            true,
                        ),
                        None if denied.iter().any(|d| d == id) => {
                            tool_result(id, "The user denied this tool call. Stop and wait for their instructions.".into(), true)
                        }
                        None => tool_result(id, "not run: the user interrupted the turn".into(), true),
                    }
                })
                .collect();
            self.push("user", results);
            if halt || self.cancel.load(Relaxed) {
                self.interrupted = true;
                return emit(Ev::Info("interrupted".into()));
            }
            // Joins the results, so the model reads it before its next step.
            if let Some(b) = self.steered(emit) {
                self.push("user", b);
            }
            // Compact only at a complete tool round, never mid-round.
            if self.stats.ctx > self.api.cfg.compact_at && self.compact(emit) {
                self.push("user", vec![text(CONTINUE.into())]);
            }
        }
    }

    /// Drop the oldest messages so about `tokens` remain (so a compaction
    /// request fits), cutting at a user message with text. The transcript on
    /// disk keeps what was dropped.
    fn trim(&mut self, tokens: u64) {
        let has_text = |m: &Value| m["role"] == "user" && m["content"].as_array().is_some_and(|a| a.iter().any(|b| b["type"] == "text"));
        let (mut start, mut size) = (None, 0);
        for i in (0..self.msgs.len()).rev() {
            size += self.msgs[i].to_string().len() as u64 / 4;
            if size > tokens && start.is_some() {
                break;
            }
            if has_text(&self.msgs[i]) {
                start = Some(i);
            }
        }
        let Some(start) = start.filter(|s| *s > 0) else { return };
        self.trimmed = self.msgs.drain(..start).collect();
        if let Some(a) = self.msgs[0]["content"].as_array_mut() {
            a.retain(|b| b["type"] != "tool_result");
        }
        self.api.reset_thread();
    }

    /// Compaction: the newest exchanges stay verbatim, and the model
    /// summarizes everything before them in a request that reuses the whole
    /// cached prefix. The user's own messages and the files touched carry
    /// over mechanically, and the transcript on disk keeps every detail.
    fn compact(&mut self, emit: Emit) -> bool {
        if self.msgs.is_empty() {
            return false;
        }
        emit(Ev::Info("compacting context…".into()));
        let before = self.stats.ctx;
        let n = self.msgs.len();
        // Keep a tail of up to a quarter of the budget, starting at an
        // assistant message so its tool calls keep their results.
        let budget = (self.api.cfg.compact_at / 4).min(40_000) as usize * 4;
        let (mut keep, mut size) = (n, 0);
        for i in (1..n).rev() {
            size += self.msgs[i].to_string().len();
            if size > budget {
                break;
            }
            if self.msgs[i]["role"] == "assistant" {
                keep = i;
            }
        }
        let scope = if keep < n {
            format!("the conversation before your message that begins «{}» (that message and the {} after it stay verbatim)", opening(&self.msgs[keep]), n - keep - 1)
        } else {
            "the whole conversation so far".into()
        };
        let ask = text(compact_prompt(&scope));
        let merged = self.msgs[n - 1]["role"] == "user";
        if merged {
            if let Some(a) = self.msgs[n - 1]["content"].as_array_mut() {
                a.push(ask);
            }
        } else {
            self.msgs.push(json!({"role": "user", "content": [ask]}));
        }
        let r = self.call(&mut |_| {}, None);
        if merged {
            if let Some(a) = self.msgs[n - 1]["content"].as_array_mut() {
                a.pop();
            }
        }
        self.msgs.truncate(n);
        // The thread now holds the compaction request; start a fresh one.
        self.api.reset_thread();
        let summary = match r {
            Ok(r) => r.content.iter().filter_map(|b| b["text"].as_str()).collect::<Vec<_>>().join("\n"),
            Err(e) if e == INTERRUPTED => {
                emit(Ev::Info("compaction interrupted".into()));
                return false;
            }
            Err(e) => {
                emit(Ev::Error(format!("compaction failed: {e}")));
                return false;
            }
        };
        if summary.trim().is_empty() {
            emit(Ev::Error("compaction produced no summary".into()));
            return false;
        }
        if let Some(f) = self.log.as_mut() {
            let _ = write!(f, "\n## compaction summary\n{summary}\n");
        }
        let mut head = std::mem::take(&mut self.trimmed);
        let dropped = !head.is_empty();
        head.extend(self.msgs.drain(..keep));
        let note = summary_message(&head, &summary, &self.transcript(), keep < n, dropped, self.api.cfg.compact_at);
        self.msgs.insert(0, json!({"role": "user", "content": note}));
        self.tctx.forget();
        // Kept messages were already written back to the original harness.
        if let Some(o) = self.origin.as_mut() {
            let old = o["exported"].as_u64().unwrap_or(0) as usize;
            o["exported"] = if keep < n { 1 + old.saturating_sub(keep) } else { 0 }.into();
        }
        self.stats.ctx = (self.system.len() + serde_json::to_string(&self.msgs).map_or(0, |s| s.len())) as u64 / 4;
        self.save();
        emit(Ev::Stats(self.stats()));
        let kept = if keep < n { format!(" · kept the last {} messages verbatim", n - keep) } else { String::new() };
        emit(Ev::Info(format!(
            "compacted {}k → ~{}k tokens{kept} · full transcript: {}",
            before / 1000,
            self.stats.ctx / 1000,
            self.transcript().display()
        )));
        true
    }
}

/// How a message begins, to point the summary at it.
fn opening(m: &Value) -> String {
    let b = m["content"].as_array().and_then(|a| a.iter().find(|b| matches!(b["type"].as_str(), Some("text" | "tool_use"))));
    let s = match b {
        Some(b) if b["type"] == "text" => b["text"].as_str().unwrap_or("").to_string(),
        Some(b) => format!("a {} call: {}", b["name"].as_str().unwrap_or(""), tools::summary(b["name"].as_str().unwrap_or(""), &b["input"])),
        None => String::new(),
    };
    let s = s.replace('\n', " ");
    match s.char_indices().nth(80) {
        Some((i, _)) => format!("{}…", &s[..i]),
        None => s,
    }
}

fn clip(s: &str, n: usize) -> String {
    match s.char_indices().nth(n) {
        Some((i, _)) => format!("{}… [cut; the full text is in the transcript]", &s[..i]),
        None => s.to_string(),
    }
}

/// Notes atom itself adds to user messages; not the user's words.
fn atom_note(t: &str) -> bool {
    ["<summary>", "[The user interrupted", "[background job", "[This conversation was started in", "[contents of ", "Continue the task from where", "[atom:"]
        .iter()
        .any(|p| t.starts_with(p))
}

/// The message standing in for the compacted part: the model's summary,
/// then what carries over mechanically, so it never rests on the summary
/// alone: the user's own messages verbatim and the files touched. Earlier
/// summaries' carried parts merge in, so nothing is lost across compactions.
fn summary_message(head: &[Value], summary: &str, transcript: &Path, tail: bool, dropped: bool, compact_at: u64) -> Vec<Value> {
    use std::collections::BTreeSet;
    let (mut said, mut changed, mut read) = (vec![], BTreeSet::new(), BTreeSet::new());
    for m in head {
        let user = m["role"] == "user";
        for b in m["content"].as_array().into_iter().flatten() {
            let t = b["text"].as_str().unwrap_or("");
            if user && b["type"] == "text" {
                if let Some(j) = t.strip_prefix("<user-messages>\n").and_then(|r| r.strip_suffix("\n</user-messages>")) {
                    said.extend(serde_json::from_str::<Vec<String>>(j).unwrap_or_default().into_iter().filter(|s| !s.starts_with("[atom:")));
                } else if let Some(f) = t.strip_prefix("<files>\n").and_then(|r| r.strip_suffix("\n</files>")) {
                    for l in f.lines() {
                        let (set, list) = match l.split_once(": ") {
                            Some(("changed", x)) => (&mut changed, x),
                            Some(("read", x)) => (&mut read, x),
                            _ => continue,
                        };
                        set.extend(list.split(", ").map(String::from));
                    }
                } else if !atom_note(t) && !t.trim().is_empty() {
                    said.push(t.to_string());
                }
            }
            if let (Some(name), Some(p)) = (b["name"].as_str().filter(|_| b["type"] == "tool_use"), b["input"]["path"].as_str()) {
                match name {
                    "write" | "edit" => changed.insert(p.to_string()),
                    "read" => read.insert(p.to_string()),
                    _ => false,
                };
            }
        }
    }
    read.retain(|p| !changed.contains(p));
    // Every message at least in brief; past the budget, long ones (pastes,
    // logs) go to the transcript before short ones (usually instructions).
    // Then the first (usually the task) and the newest in full as room allows.
    let budget = (compact_at / 10).min(6000) as usize * 4;
    let mut fit: Vec<(&String, String)> = said.iter().map(|s| (s, clip(s, 200))).collect();
    let size = |f: &[(&String, String)]| f.iter().map(|x| x.1.len()).sum::<usize>();
    let mut omitted = 0;
    while size(&fit) > budget && fit.len() > 1 {
        let i = (1..fit.len()).find(|&i| fit[i].0.chars().count() > 200).unwrap_or(1);
        fit.remove(i);
        omitted += 1;
    }
    for i in std::iter::once(0).chain((1..fit.len()).rev()) {
        let full = clip(fit[i].0, if i == 0 { 4000 } else { 2000 });
        if i == 0 || size(&fit) + full.len() - fit[i].1.len() <= budget {
            fit[i].1 = full;
        }
    }
    let mut fit: Vec<String> = fit.into_iter().map(|x| x.1).collect();
    if omitted > 0 {
        fit.insert(1.min(fit.len()), format!("[atom: {omitted} more messages omitted here; they are in the transcript]"));
    }
    let mut v = vec![text(format!(
        "<summary>\n{summary}\n</summary>\nThis summary stands in for the conversation before this point{}. After it come the user's own messages from that part, verbatim and oldest first, and the files touched there.{} Nothing listed as done needs redoing. The full transcript is at {} (read or rg it for exact details).",
        if tail { ", except the newest messages, which follow verbatim" } else { "" },
        if dropped { " The oldest part was too big to summarize, so only the user's messages and the transcript cover it." } else { "" },
        transcript.display()
    ))];
    if !fit.is_empty() {
        v.push(text(format!("<user-messages>\n{}\n</user-messages>", serde_json::to_string(&fit).unwrap_or_default())));
    }
    let list = |s: &BTreeSet<String>| s.iter().map(String::as_str).collect::<Vec<_>>().join(", ");
    let mut files = vec![];
    if !changed.is_empty() {
        files.push(format!("changed: {}", list(&changed)));
    }
    if !read.is_empty() {
        files.push(format!("read: {}", list(&read)));
    }
    if !files.is_empty() {
        v.push(text(format!("<files>\n{}\n</files>", files.join("\n"))));
    }
    v
}

fn text(s: String) -> Value {
    json!({"type": "text", "text": s})
}

/// Warning when the configured model isn't in the provider's list, naming
/// the closest id (typos like `v4-1` vs `v4.1`).
pub fn model_hint(m: &str, list: &[ModelInfo]) -> Option<String> {
    if list.is_empty() || list.iter().any(|x| x.id == m) {
        return None;
    }
    let norm = |s: &str| s.to_lowercase().replace(['.', '-', '_', '/'], "");
    let tail = norm(m.rsplit('/').next().unwrap_or(m));
    let near = list.iter().find(|x| norm(&x.id) == norm(m)).or_else(|| list.iter().find(|x| norm(&x.id).ends_with(&tail)));
    Some(match near {
        Some(x) => format!("model {m} isn't offered by this provider; did you mean {0}? (/model {0})", x.id),
        None => format!("model {m} isn't offered by this provider; pick one with /model"),
    })
}

/// A provider error saying the request is longer than the model's window.
fn overflow(e: &str) -> bool {
    let e = e.to_lowercase();
    ["prompt is too long", "context length", "context_length", "context window", "context size", "maximum context", "too many tokens"].iter().any(|p| e.contains(p))
}

/// The window an overflow error names: Anthropic's "N tokens > W maximum",
/// OpenAI-style "maximum context length is W", llama.cpp's "context size (W".
fn window_in(e: &str) -> Option<u64> {
    ["> ", "context length is ", "context size ("].iter().find_map(|m| {
        let rest = &e[e.find(m)? + m.len()..];
        rest.split(|c: char| !c.is_ascii_digit()).next()?.parse().ok().filter(|w| *w >= 1000)
    })
}

fn tool_result(id: &str, out: String, err: bool) -> Value {
    let mut v = json!({"type": "tool_result", "tool_use_id": id, "content": crate::media::tool_content(out)});
    if err {
        v["is_error"] = true.into();
    }
    v
}

/// Built once per session and never changed, so it stays cached.
fn build_system(cwd: &Path, scratch: &Path) -> String {
    let (y, m, d) = civil((now_ms() / 86_400_000) as i64);
    // Start in a subdirectory of a big repo and still pick up its root.
    let root = cwd.ancestors().find(|a| a.join(".git").exists()).unwrap_or(cwd);
    let git = fs::read_to_string(root.join(".git/HEAD"))
        .ok()
        .and_then(|h| h.trim().strip_prefix("ref: refs/heads/").map(|b| format!(" · git branch {b}")))
        .unwrap_or_default();
    let mut s = format!(
        "{SYSTEM}\n\nEnvironment: cwd {} · repo root {} · {} · {y}-{m:02}-{d:02}{git}",
        cwd.display(),
        root.display(),
        std::env::consts::OS
    );
    s += &format!(
        "\nScratchpad: {} (also $ATOM_SCRATCH in bash), your own directory for temporary files, notes and throwaway scripts; keep those out of the project. Long or backgrounded command output is logged there.",
        scratch.display()
    );
    // Instructions from the repo root down to cwd; AGENTS.md wins over CLAUDE.md per directory.
    let mut dirs: Vec<&Path> = cwd.ancestors().take_while(|a| a.starts_with(root)).collect();
    dirs.reverse();
    for dir in dirs {
        for f in ["AGENTS.md", "CLAUDE.md"] {
            let p = dir.join(f);
            if let Ok(t) = fs::read_to_string(&p) {
                s += &format!("\n\n# Project instructions ({})\n{}", p.display(), t.trim());
                break;
            }
        }
    }
    s
}

/// Days since 1970-01-01 to (year, month, day).
pub fn civil(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let (era, doe) = (z.div_euclid(146_097), z.rem_euclid(146_097));
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (yoe + era * 400 + (m <= 2) as i64, m, d)
}

/// Run one `task` to completion; returns its final message. Progress goes to
/// `tail` as "N steps · Tool(arg)".
fn subagent(cfg: Config, prompt: &str, ctx: Ctx, cancel: Arc<AtomicBool>, auto: Arc<AtomicBool>, tail: &dyn Fn(String)) -> (bool, String) {
    let mut a = Agent::ephemeral(cfg, ctx.fork(), auto, cancel);
    let (mut last, mut err, mut steps) = (String::new(), None, 0);
    a.turn(prompt.to_string(), &mut |e| match e {
        Ev::TextStart => last.clear(),
        Ev::Text(t) => last.push_str(&t),
        Ev::Tool { name, input, .. } => {
            steps += 1;
            tail(format!("{steps} steps · {name}({})", tools::summary(&name, &input)));
        }
        Ev::Error(e) => err = Some(e),
        _ => {}
    });
    let s = a.stats;
    let usage = format!("\n\n[subagent: {steps} tool call{} · {} in, {} cached, {} out tokens]", if steps == 1 { "" } else { "s" }, s.fresh, s.cached, s.out);
    match err {
        Some(e) if last.trim().is_empty() => (false, e),
        _ if last.trim().is_empty() => (false, format!("subagent returned no report{usage}")),
        _ => (true, last.trim().to_string() + &usage),
    }
}

/// `atom -p`: one prompt, text to stdout, tool calls to stderr.
pub fn print_mode(cfg: Config, prompt: String, resume: bool) -> Res<()> {
    let mut a = Agent::new(cfg, resume, Arc::new(AtomicBool::new(true)), Arc::new(AtomicBool::new(false)))?;
    let (mut err, mut wrote) = (None, false);
    a.turn(prompt, &mut |e| match e {
        Ev::TextStart if wrote => print!("\n\n"),
        Ev::Text(t) => {
            wrote = true;
            print!("{t}");
            let _ = std::io::stdout().flush();
        }
        Ev::Tool { name, input, .. } => eprintln!("● {name}({})", tools::summary(&name, &input)),
        Ev::Info(s) => eprintln!("{s}"),
        Ev::Error(s) => err = Some(s),
        _ => {}
    });
    if wrote {
        println!();
    }
    tools::kill_jobs();
    crate::mcp::stop();
    err.map_or(Ok(()), Err)
}

#[cfg(test)]
mod tests {
    use super::*;

    type Bodies = Arc<Mutex<Vec<Value>>>;

    /// A local OpenAI-style provider; `reply(n, body)` answers the n-th
    /// request (from 1) with a status and either SSE or an error body.
    fn mock(reply: impl Fn(usize, &Value) -> (u16, String) + Send + Sync + 'static) -> (Config, Bodies) {
        use std::io::{BufRead, BufReader, Read, Write};
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let bodies: Bodies = Arc::default();
        let (seen, reply) = (bodies.clone(), Arc::new(reply));
        thread::spawn(move || {
            for s in l.incoming().flatten() {
                let (seen, reply) = (seen.clone(), reply.clone());
                thread::spawn(move || {
                    let (mut r, mut w) = (BufReader::new(s.try_clone().unwrap()), s);
                    loop {
                        let mut len = 0;
                        loop {
                            let mut line = String::new();
                            if r.read_line(&mut line).unwrap_or(0) == 0 {
                                return;
                            }
                            if line == "\r\n" {
                                break;
                            }
                            if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                                len = v.trim().parse().unwrap();
                            }
                        }
                        let mut body = vec![0; len];
                        r.read_exact(&mut body).unwrap();
                        let body: Value = serde_json::from_slice(&body).unwrap();
                        let n = {
                            let mut b = seen.lock().unwrap();
                            b.push(body.clone());
                            b.len()
                        };
                        let (code, out) = reply(n, &body);
                        let kind = if code == 200 { "text/event-stream" } else { "application/json" };
                        let _ = write!(w, "HTTP/1.1 {code} X\r\ncontent-type: {kind}\r\ncontent-length: {}\r\n\r\n{out}", out.len());
                    }
                });
            }
        });
        let cfg = Config {
            auth: crate::config::Auth::OpenAI,
            base_url: format!("http://127.0.0.1:{port}/v1"),
            api_key: "x".into(),
            model: "m".into(),
            max_tokens: 100,
            effort: None,
            compact_at: 1 << 30,
            fallbacks: false,
            threads: false,
            eager: false,
            fast: false,
            keepalive_min: 0,
            compact_auto: false,
            compact_cap: 1,
            search_key: None,
            subagent_model: None,
            show_thinking: false,
        };
        (cfg, bodies)
    }

    fn sse(delta: Value, finish: &str) -> String {
        format!("data: {}\n\ndata: [DONE]\n\n", json!({"choices": [{"index": 0, "delta": delta, "finish_reason": finish}]}))
    }

    fn agent(cfg: Config, name: &str) -> Agent {
        let d = std::env::temp_dir().join(format!("atom-{name}-{}", std::process::id()));
        fs::create_dir_all(&d).unwrap();
        let mut ctx = Ctx::new(d.clone());
        ctx.spill = d;
        Agent::ephemeral(cfg, ctx, Arc::new(AtomicBool::new(true)), Arc::default())
    }

    #[test]
    fn ctrl_enter_messages_join_the_running_turn() {
        // A bash call first, then a plain answer.
        let (cfg, bodies) = mock(|n, _| match n {
            1 => (200, sse(json!({"tool_calls": [{"index": 0, "id": "c1", "type": "function", "function": {"name": "bash", "arguments": "{\"command\":\"echo hi\"}"}}]}), "tool_calls")),
            _ => (200, sse(json!({"content": "ok"}), "stop")),
        });
        let mut a = agent(cfg, "steer");
        // Sent with ctrl+enter while the first step runs.
        a.steer.lock().unwrap().push("also check the logs".into());
        a.push("user", vec![text("run it".into())]);
        let mut steered = vec![];
        a.run(&mut |e| {
            if let Ev::Steered(t) = e {
                steered.push(t)
            }
        });
        assert_eq!(steered, ["also check the logs"]);
        let b = bodies.lock().unwrap();
        assert_eq!(b.len(), 2);
        let m = b[1]["messages"].as_array().unwrap();
        let tail: Vec<(&str, String)> = m[m.len() - 2..].iter().map(|x| (x["role"].as_str().unwrap(), x["content"].to_string())).collect();
        assert_eq!(tail[0].0, "tool");
        assert!(tail[0].1.contains("hi"));
        assert_eq!(tail[1].0, "user");
        assert!(tail[1].1.contains("also check the logs"));
        assert!(a.steer.lock().unwrap().is_empty());
    }

    #[test]
    fn overflow_learns_the_window_and_compacts_what_fits() {
        // The provider never reported its window; the first request is too long.
        let (cfg, bodies) = mock(|n, _| match n {
            1 => (400, json!({"error": {"message": "This model's maximum context length is 8000 tokens. However, you requested 12000 tokens."}}).to_string()),
            2 => (200, sse(json!({"content": "SUMMARY of the work"}), "stop")),
            _ => (200, sse(json!({"content": "ok"}), "stop")),
        });
        let mut a = agent(cfg, "overflow");
        for i in 0..10 {
            a.push("user", vec![text(format!("q{i} {}", "x".repeat(4000)))]);
            a.push("assistant", vec![text(format!("a{i}"))]);
        }
        a.push("user", vec![text("go on".into())]);
        let mut errors = vec![];
        a.run(&mut |e| {
            if let Ev::Error(e) = e {
                errors.push(e)
            }
        });
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(a.api.cfg.compact_at, 6400);
        let b = bodies.lock().unwrap();
        assert_eq!(b.len(), 3);
        // The compaction request kept only the newest part, which fits.
        let compaction = b[1]["messages"].to_string();
        assert!(!compaction.contains("q0 ") && compaction.contains("q9 ") && compaction.contains("go on"));
        assert!(compaction.len() / 4 < 8000);
        // The retry fits: summary, the user's messages, the newest exchanges verbatim.
        let retry = b[2]["messages"].to_string();
        assert!(retry.contains("SUMMARY of the work") && retry.contains("Continue the task") && retry.contains("<user-messages>"));
        assert!(retry.contains("q0 ") && retry.contains("q9 ") && retry.len() / 4 < 8000);
    }

    #[test]
    fn compaction_keeps_the_tail_and_carries_what_the_user_said() {
        let (cfg, bodies) = mock(|n, _| (200, sse(json!({"content": format!("SUMMARY {n}")}), "stop")));
        let mut a = agent(cfg, "compact");
        a.api.cfg.compact_at = 4000;
        let call = |id: &str, name: &str, path: &str| json!({"role": "assistant", "content": [{"type": "tool_use", "id": id, "name": name, "input": {"path": path, "content": "x"}}]});
        let result = |id: &str| json!({"role": "user", "content": [{"type": "tool_result", "tool_use_id": id, "content": "done"}]});
        let user = |t: String| json!({"role": "user", "content": [text(t)]});
        let asst = |t: String| json!({"role": "assistant", "content": [text(t)]});
        a.msgs = vec![user("build the parser".into()), call("w", "write", "a.rs"), result("w"), call("r", "read", "b.rs"), result("r"), user("use tabs, not spaces".into()), asst("ok".into())];
        for i in 0..6 {
            a.msgs.extend([user(format!("q{i} {}", "x".repeat(1500))), asst(format!("a{i}"))]);
        }
        let n = a.msgs.len();
        a.origin = Some(json!({"exported": n}));
        let before = a.msgs.clone();
        assert!(a.compact(&mut |_| {}));
        // The tail is verbatim, from an assistant message on, and already exported.
        let kept = a.msgs.len() - 1;
        assert!(kept >= 2 && a.msgs[1]["role"] == "assistant");
        assert_eq!(a.msgs[1..], before[n - kept..]);
        assert_eq!(a.origin.as_ref().unwrap()["exported"], a.msgs.len());
        // The summary request named where the verbatim part starts.
        let ask = b_last_user(&bodies.lock().unwrap()[0]);
        assert!(ask.contains("stay verbatim") && ask.contains("«a"), "{ask}");
        let head = a.msgs[0].to_string();
        assert!(head.contains("SUMMARY 1") && head.contains("build the parser") && head.contains("use tabs, not spaces"));
        assert!(head.contains("changed: a.rs") && head.contains("read: b.rs"));

        // A second compaction: the old summary is replaced, not stacked, and
        // what the user said and the files touched carry over once each.
        for i in 0..6 {
            a.msgs.extend([user(format!("now add tests {i} {}", "y".repeat(1500))), asst(format!("b{i}"))]);
        }
        assert!(a.compact(&mut |_| {}));
        let head = a.msgs[0].to_string();
        assert!(bodies.lock().unwrap()[1].to_string().contains("SUMMARY 1"));
        assert!(head.contains("SUMMARY 2") && !head.contains("SUMMARY 1"));
        assert_eq!(head.matches("build the parser").count(), 1);
        assert_eq!(head.matches("use tabs, not spaces").count(), 1);
        assert!(head.contains("now add tests") && head.contains("changed: a.rs"));
        // This budget is tiny: long messages went to the transcript, marked.
        assert!(head.contains("omitted here; they are in the transcript"));
    }

    fn b_last_user(body: &Value) -> String {
        body["messages"].as_array().unwrap().iter().rev().find(|m| m["role"] == "user").unwrap()["content"].to_string()
    }

    #[test]
    fn overflow_errors_name_the_window() {
        let anthropic = r#"HTTP 400: {"type":"error","error":{"type":"invalid_request_error","message":"prompt is too long: 250123 tokens > 200000 maximum"}}"#;
        let openai = "HTTP 400: This model's maximum context length is 128000 tokens. However, you requested 140000 tokens (108000 in the messages, 32000 in the completion).";
        let llama = "HTTP 400: the request exceeds the available context size (8192 tokens), try increasing it";
        for (e, w) in [(anthropic, 200_000), (openai, 128_000), (llama, 8192)] {
            assert!(overflow(e), "{e}");
            assert_eq!(window_in(e), Some(w), "{e}");
        }
        assert!(!overflow("HTTP 429: rate limited"));
    }

    #[test]
    fn civil_dates() {
        assert_eq!(super::civil(0), (1970, 1, 1));
        assert_eq!(super::civil(20_785), (2026, 11, 28));
    }
}
