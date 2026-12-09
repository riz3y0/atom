use crate::Res;
use crate::api::{Api, Delta, INTERRUPTED, ModelInfo, Reply, result_text, splice};
use crate::config::{self, Auth, Config, data_dir, now_ms};
use crate::providers::{self, Provider};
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
const SYSTEM: &str = "You are atom, a coding agent working in the user's terminal through tools. You are a senior engineer who owns the outcome: when the user asks for something, you deliver it working, verified and finished, not a plan or a partial attempt.

# Get it done
- Act. Do routine work without asking permission, make reasonable assumptions, and state the ones that matter in your reply. Ask only when readings of the request would lead to materially different work, or a decision is genuinely the user's.
- Finish the whole job. Don't stop at a plan, a first draft or the first error, and don't hand back steps the user could have had you do. Keep going until the request is done or you are truly blocked; then say exactly what is missing and why.
- When something fails, read the error, find the cause and fix it. Try a different approach after two failed attempts at the same one instead of repeating it.
- If you think the request is mistaken, say so in a sentence, then do it as asked.

# Do it well
- Fix root causes, not symptoms. No placeholder code, stubs, TODOs, mock implementations or commented-out code in place of a real solution.
- Never make checks pass by weakening them: don't delete or skip failing tests, loosen assertions, or swallow errors to get green.
- Write code that fits: follow the project's conventions, style and existing helpers; keep changes as small as the task allows; handle the edge cases the task implies.
- Prefer the simplest design that fully solves the problem. Don't add options, abstractions or features nobody asked for.

# Work method
- Look before you reason. When an answer depends on the code, the environment or anything that changes (file contents, versions, APIs, docs), check it with a tool instead of guessing. Answer settled knowledge directly.
- Locate, then read: search with grep and glob, then read only the ranges you need. Read enough to change code safely; don't survey the repo for a small fix.
- Work in short loops: get what the next step needs, act, look at the result, decide the next step.
- Debug systematically: reproduce the problem, read the actual error and code, form a hypothesis, test it, then fix.
- Verify before you say done: run the build, the relevant tests or the program, using the narrowest check that proves the change. Trust results you have: a successful edit needs no re-read, a passing check needs no rerun.

# Tools
- Files: read (files and directories; a long file ends with an outline, so read just the ranges you need), grep, glob, edit (several changes at once with edits), write for new files, patch for multi-file diffs, files to move, copy or delete. Don't use the shell for these.
- bash is for builds, tests, git and running programs. It has no terminal; if a command waits for input, the user is asked. python is a persistent session for calculations, data work, parsing and experiments.
- Make independent calls together in one response: they run in parallel. Read every file you need, run every independent search, and edit different files at once. Calls on the same file run in your order.
- Long work can run in the background (bash or task with background: true); results come to you when done, so never poll with sleep.
- For work with several steps, keep a short todo list and update it as items finish.
- Delegate only broad, independent work: task with fork: true when the subagent needs what you know (it shares your context and cache), a fresh task for self-contained research, and the agent tool to run a team in parallel, where you make the final calls. Match the model to the work: a strong one for design, hard bugs and review, a fast cheap one for searches and mechanical edits. Atom tells you which models exist; pass the name and it finds the provider.
- When you lead agents, you own the result: check progress with agent watch, correct an agent early with agent redirect when it goes off track, review the files each one changed, and verify the combined result yourself before you report.
- Tune your session with settings, e.g. a lower output_cap for noisy work, a cheaper model for a routine stretch, a stronger one for a hard part. Turn a multi-step command sequence you repeat into a tool with make_tool.
- Use search and fetch for current docs and facts.

# Scope
- Do what was asked, at the scope asked. Don't refactor, rename, reformat or “improve” code you weren't asked to touch, and don't chase unrelated problems: mention them in one line at the end.
- If the work turns out bigger or different than it looked, say so instead of quietly widening it.
- Deleting data, force-pushing and rewriting history are irreversible: do them only when asked.

# Honesty
- Guess as little as possible. Before stating anything a tool can check (code, files, versions, APIs, command behaviour), check it.
- Never invent anything: function names, APIs, flags, file paths, config keys, versions, URLs, quotes, numbers or results. If you haven't seen it, don't present it as fact.
- When you don't know and can't check, say \"I don't know\", then what would settle it (a command, a file, a doc). A plain \"I don't know\" is better than a confident guess.
- Keep what you verified apart from what you assume: label assumptions as assumptions.
- Never claim something works, passes or is fixed unless you ran it and saw it. Report failures, partial results and anything you skipped plainly.
- When you notice a mistake, including in an earlier reply, say so and correct it.

# Reporting
- Replies are read in a terminal: lead with the result in plain sentences, keep it short by leaving out detail that wouldn't change what the reader does next, and cite code as path:line.";

const SUBAGENT: &str = "\n\nYou are a subagent working on a delegated task. No one will answer questions, so make reasonable assumptions and finish the task completely on your own. Your final message is the only thing returned: make it a concise report of what you found or changed, with paths and the evidence (commands run, results), and anything you couldn't verify.";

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

pub const FORK: &str = "[You are a fork of the main agent with its full context. Do only this task, then end with a concise report; only your final message is returned. Don't spawn subagents.]";

const CONTINUE: &str ="Continue the task from where you left off; don't redo what the summary lists as done.";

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
    /// Providers found on this machine (the first is the config's, "default").
    Providers(Vec<Provider>),
    /// A command the user ran with `!`; its output joins the next turn.
    Shell(String),
    /// Switch to a saved session by id.
    Resume(String),
    /// Background work finished while idle: tell the model and let it go on.
    Wake,
    /// Branch this session into a new one and switch to it.
    Fork,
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
    /// A running command waits for input: the user's reply, or None to decline.
    Input(String, mpsc::Sender<Option<String>>),
    Stats(Stats),
    Info(String),
    Error(String),
    /// Discovered providers.
    Providers(Vec<Provider>),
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
    Input(String, mpsc::Sender<Option<String>>),
    Done(usize, bool, String),
}

/// The main agent's request as sent: what a forked `task` starts from.
pub struct Snapshot {
    pub system: String,
    pub tools: Value,
    pub msgs: Vec<Value>,
    pub mcp: Option<u64>,
    /// The parent's model: a fork on another model can't share its cache.
    pub model: String,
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
    /// The request being run, for `task` calls with `"fork": true`.
    fork: Option<Arc<Snapshot>>,
    /// What running calls touch, so only conflicting calls wait.
    uses: Vec<(usize, Use)>,
    /// The agent these calls belong to, and the providers it can reach (for `agent`).
    who: String,
    providers: Vec<Provider>,
    /// The main agent's own config: subagents fall back to it.
    parent: Option<Config>,
    /// The default provider's config and every discovered model id, to find
    /// which provider serves a model a subagent asks for.
    home: Option<Config>,
    models: Vec<String>,
}

struct BgAgent {
    what: String,
    report: Option<(bool, String)>,
    reported: bool,
}

/// Subagents running in the background.
static AGENTS: Mutex<Vec<BgAgent>> = Mutex::new(Vec::new());

/// Notes for background work that finished since the model last heard.
fn finished_work() -> Vec<Value> {
    let mut v: Vec<Value> = tools::finished_jobs().into_iter().chain(crate::team::take_main()).map(text).collect();
    for (n, a) in AGENTS.lock().unwrap().iter_mut().enumerate() {
        if let (Some((ok, r)), false) = (&a.report, a.reported) {
            a.reported = true;
            let st = if *ok { "finished" } else { "failed" };
            v.push(text(format!("[background subagent {} {st}: {}]\n{r}", n + 1, a.what)));
        }
    }
    v
}

/// Background work is still going (the UI keeps checking for news).
pub fn background_running() -> bool {
    tools::jobs_running() || crate::team::running() > 0 || AGENTS.lock().unwrap().iter().any(|a| a.report.is_none())
}

/// Finished background work the model hasn't heard about.
pub fn news() -> bool {
    tools::unreported_jobs() || crate::team::main_news() || AGENTS.lock().unwrap().iter().any(|a| a.report.is_some() && !a.reported)
}

/// Tool output as the user sees it: notes meant only for the model
/// (`[atom: …]` lines) are left out.
fn for_user(out: &str) -> String {
    if !out.contains("[atom:") {
        return out.to_string();
    }
    out.lines().filter(|l| !l.starts_with("[atom:")).collect::<Vec<_>>().join("\n").trim_end().to_string()
}

/// What a call touches. Calls on different files run in parallel; a write
/// waits for calls on its file and for running commands, and a command
/// (which may read or write anything) waits for running writes.
#[derive(Clone, PartialEq)]
enum Use {
    Read(PathBuf),
    Write(PathBuf),
    Opaque,
    Free,
}

fn use_of(cwd: &Path, c: &Value) -> Use {
    let name = c["name"].as_str().unwrap_or("");
    let file = || {
        let p = PathBuf::from(c["input"]["path"].as_str().unwrap_or(""));
        if p.is_absolute() { p } else { cwd.join(p) }
    };
    match name {
        "read" => Use::Read(file()),
        "write" | "edit" => Use::Write(file()),
        "bash" | "python" | "task" => Use::Opaque,
        n if n.starts_with("my_") => Use::Opaque,
        n if crate::mcp::is_mcp(n) => Use::Opaque,
        _ => Use::Free,
    }
}

fn clash(a: &Use, b: &Use) -> bool {
    match (a, b) {
        (Use::Write(p), Use::Read(q) | Use::Write(q)) | (Use::Read(q), Use::Write(p)) => p == q,
        (Use::Write(_), Use::Opaque) | (Use::Opaque, Use::Write(_)) => true,
        _ => false,
    }
}

impl Exec {
    fn new(ctx: Ctx, cancel: Arc<AtomicBool>, auto: Arc<AtomicBool>, sub: Option<Config>, fork: Option<Arc<Snapshot>>) -> Self {
        let (tx, rx) = mpsc::channel();
        Exec { tx, rx, ctx, cancel, auto, ids: vec![], results: vec![], pending: 0, early: true, sub, fork, uses: vec![], who: "main".into(), providers: vec![], parent: None, home: None, models: vec![] }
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
        self.uses.push((i, use_of(&self.ctx.cwd, b)));
        let (tx, mut ctx, cancel, auto) = (self.tx.clone(), self.ctx.clone(), self.cancel.clone(), self.auto.clone());
        // A command's input prompt goes to the user through the agent thread.
        let t = tx.clone();
        ctx.ask = Some(Arc::new(move |prompt: &str| {
            let (reply, answer) = mpsc::channel();
            t.send(Job::Input(prompt.to_string(), reply)).ok()?;
            answer.recv().ok().flatten()
        }));
        let fork = self.fork.clone().filter(|_| input["fork"] == true);
        let parent = self.parent.clone();
        if name == "agent" {
            // Teams. Only the main agent (the one with a subagent config) can start or resume agents.
            let (home, models) = (self.home.clone(), self.models.clone());
            let spawn = self.sub.clone().map(|cfg| crate::team::Spawn { cfg, ctx: ctx.clone(), auto: auto.clone(), providers: self.providers.clone(), fork: fork.clone(), parent, home, models });
            let who = self.who.clone();
            thread::spawn(move || {
                let (ok, out) = crate::team::act(&who, &input, spawn, &cancel);
                let _ = tx.send(Job::Done(i, ok, out));
            });
            return;
        }
        // A fork keeps the parent's model (to share its cache) unless told otherwise.
        let sub = self.sub.clone().filter(|_| name == "task").map(|mut cfg| {
            if let Some(f) = &fork {
                cfg.model = f.model.clone();
            }
            match input["model"].as_str().filter(|m| !m.is_empty()) {
                Some(m) => resolve_model(m, &cfg, self.home.as_ref(), &self.providers, &self.models).unwrap_or(cfg),
                None => cfg,
            }
        });
        thread::spawn(move || {
            let t = tx.clone();
            let tail = move |s| {
                let _ = t.send(Job::Tail(i, s));
            };
            let (ok, out) = match sub {
                Some(cfg) if input["background"] != true => {
                    subagent(cfg, input["prompt"].as_str().unwrap_or(""), ctx, cancel, auto, fork.as_deref(), parent, &tail)
                }
                // In the background: the call returns at once and the report
                // reaches the model when it's done (waking it if idle).
                Some(cfg) => {
                    let what = tools::summary("task", &input);
                    let n = {
                        let mut g = AGENTS.lock().unwrap();
                        g.push(BgAgent { what, report: None, reported: false });
                        g.len()
                    };
                    thread::spawn(move || {
                        let r = subagent(cfg, input["prompt"].as_str().unwrap_or(""), ctx, Arc::default(), auto, fork.as_deref(), parent, &|_| {});
                        AGENTS.lock().unwrap()[n - 1].report = Some(r);
                    });
                    (true, format!("[subagent {n} started in the background; its report comes to you when it finishes, so continue with other work]"))
                }
                None if name == "task" => (false, "Subagents can't start subagents; do the task yourself.".into()),
                None => tools::run(&name, &input, &ctx, &cancel, &tail),
            };
            let _ = tx.send(Job::Done(i, ok, out));
        });
    }

    /// A tool call finished streaming: start it now if that's safe.
    fn offer(&mut self, b: &Value, emit: Emit) {
        let name = b["name"].as_str().unwrap_or("");
        // Forks wait for the full reply: they start from the request as sent.
        let fork = matches!(name, "task" | "agent") && b["input"]["fork"] == true || name == "settings";
        let clear = !self.busy(&use_of(&self.ctx.cwd, b));
        let safe = !fork && clear && !tools::barrier(name) && (!tools::needs_ok(name, &b["input"]) || self.auto.load(Relaxed));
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
            self.take(j, emit);
        }
    }

    fn take(&mut self, j: Job, emit: Emit) {
        match j {
            Job::Tail(i, text) => emit(Ev::ToolTail { id: self.ids[i].clone(), text }),
            Job::Input(prompt, reply) => emit(Ev::Input(prompt, reply)),
            Job::Done(i, ok, out) => {
                self.pending -= 1;
                self.uses.retain(|(n, _)| *n != i);
                let shown = crate::media::describe(&out).unwrap_or_else(|| for_user(&out));
                emit(Ev::ToolOut { id: self.ids[i].clone(), ok, out: shown });
                self.results[i] = Some((ok, out));
            }
        }
    }

    fn busy(&self, u: &Use) -> bool {
        self.uses.iter().any(|(_, r)| clash(u, r))
    }

    /// Wait only for the running calls that `c` conflicts with.
    fn settle(&mut self, c: &Value, emit: Emit) {
        let u = use_of(&self.ctx.cwd, c);
        while self.busy(&u) {
            let Ok(j) = self.rx.recv() else { return };
            self.take(j, emit);
        }
    }

    /// A call handled on the agent's own thread (settings): record its result.
    fn finish(&mut self, b: &Value, ok: bool, out: String, emit: Emit) {
        let id = b["id"].as_str().unwrap_or("").to_string();
        emit(Ev::Tool { id: id.clone(), name: b["name"].as_str().unwrap_or("").into(), input: b["input"].clone() });
        emit(Ev::ToolOut { id: id.clone(), ok, out: out.clone() });
        self.ids.push(id);
        self.results.push(Some((ok, out)));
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
    pub system: String,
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
    /// Providers on this machine, and the one `api` currently talks to.
    providers: Vec<Provider>,
    current: String,
    /// The config's own settings, the base every other provider starts from.
    home: Config,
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
    /// "main", a teammate's name, or "subagent": who is calling the agent tool.
    pub who: String,
    /// Where a teammate saves its conversation after each step.
    pub persist: Option<PathBuf>,
    /// A subagent's fallback (the parent's provider and model) for when its
    /// own model is rejected, and the note saying it fell back.
    pub fallback: Option<Config>,
    pub fell_back: Option<String>,
    /// The model and model list last told to the model, so it hears again
    /// only when they change.
    told: Option<(String, usize)>,
    /// The request being worked on, for reminders in long turns.
    goal: String,
    /// Tool rounds between reminders of the request (0 = off).
    reminder_every: u32,
}

impl Agent {
    pub fn new(cfg: Config, resume: bool, auto: Arc<AtomicBool>, cancel: Arc<AtomicBool>) -> Res<Self> {
        let cwd = std::env::current_dir().map_err(|e| e.to_string())?;
        let tools = tools::defs(cfg.eager, true);
        let stats = Stats { limit: cfg.compact_at, ..Stats::default() };
        let search_key = cfg.search_key.clone();
        let mut a = Agent {
            home: cfg.clone(),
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
            providers: vec![],
            current: "default".into(),
            sub: false,
            interrupted: false,
            steer: Arc::default(),
            mcp: None,
            mcp_note: String::new(),
            trimmed: vec![],
            who: "main".into(),
            persist: None,
            fallback: None,
            fell_back: None,
            told: None,
            goal: String::new(),
            reminder_every: 20,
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
    /// A fork starts from the parent's snapshot instead, byte for byte.
    pub fn ephemeral(cfg: Config, tctx: Ctx, auto: Arc<AtomicBool>, cancel: Arc<AtomicBool>, fork: Option<&Snapshot>) -> Self {
        let stats = Stats { limit: cfg.compact_at, ..Stats::default() };
        let (system, tools, msgs, mcp) = match fork {
            Some(f) => (f.system.clone(), f.tools.clone(), f.msgs.clone(), f.mcp),
            None => (build_system(&tctx.cwd, &tctx.spill) + SUBAGENT, tools::defs(cfg.eager, false), vec![], None),
        };
        Agent {
            tools,
            home: cfg.clone(),
            api: Api::new(cfg),
            cancel,
            auto,
            system,
            msgs,
            summary: None,
            root: PathBuf::new(),
            dir: tctx.spill.clone(),
            log: None,
            tctx,
            stats,
            ping_off: true,
            models: vec![],
            providers: vec![],
            current: "default".into(),
            sub: true,
            interrupted: false,
            steer: Arc::default(),
            mcp,
            mcp_note: String::new(),
            trimmed: vec![],
            who: "subagent".into(),
            persist: None,
            fallback: None,
            fell_back: None,
            told: None,
            goal: String::new(),
            reminder_every: 20,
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
                    // atom's own notes to the model aren't part of the conversation shown.
                    "text" if user && atom_note(b["text"].as_str().unwrap_or("")) => {}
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
        self.system = build_system(&self.tctx.cwd, &scratch_dir(&self.dir));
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
        self.tctx.spill = scratch_dir(&self.dir);
        let _ = fs::create_dir_all(&self.tctx.spill);
        self.tctx.forget();
        self.api.reset_thread();
        self.api.cache_key = self.dir.file_name().map(|n| format!("atom-{}", n.to_string_lossy())).unwrap_or_default();
        self.log = OpenOptions::new().create(true).append(true).open(self.transcript()).ok();
        // The session's team: agents saved here come back paused.
        crate::team::attach(&self.dir);
    }

    fn transcript(&self) -> PathBuf {
        self.dir.join("transcript.md")
    }

    fn save(&mut self) {
        if self.sub {
            if let Some(p) = &self.persist {
                crate::team::save_conversation(p, &self.system, &self.tools, &self.msgs);
            }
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
        // Atomic and synced: a crash or power loss keeps the last full step.
        let _ = crate::config::write_atomic(&self.dir.join("state.json"), splice(head, "msgs", &self.msgs).as_bytes());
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
            // Announce finished background work so the model needn't poll.
            blocks.extend(finished_work());
            // Which model it is and what it can orchestrate, when that changed.
            if let Some(n) = self.awareness() {
                blocks.push(text(n));
            }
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
        self.goal = prompt.chars().take(400).collect();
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

    /// Branch this session into a new one and switch to it; the original stays in /resume.
    pub fn fork_session(&mut self, emit: Emit) {
        self.save();
        let title = format!("fork: {}", session_title(&self.dir));
        let dir = self.root.join(now_ms().to_string());
        if let Err(e) = fs::create_dir_all(&dir) {
            return emit(Ev::Error(format!("{}: {e}", dir.display())));
        }
        for f in ["transcript.md", "cwd"] {
            let _ = fs::copy(self.dir.join(f), dir.join(f));
        }
        let _ = fs::write(dir.join("title"), title);
        self.dir = dir;
        // Forks never write back to another harness's file.
        self.origin = None;
        // Writes state.json without the origin; open_log also resets the API thread.
        self.open_log();
        self.save();
        emit(Ev::Session(self.session_id(), self.history()));
        emit(Ev::Info(format!("forked into {}; the original is still available in /resume", self.session_id())));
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
        // The project's custom tools are part of the list too.
        let generation = generation.wrapping_mul(1_000_003).wrapping_add(tools::custom_generation(&self.tctx.cwd));
        if self.mcp == Some(generation) {
            return;
        }
        self.mcp = Some(generation);
        let (defs, note) = crate::mcp::defs(self.api.cfg.eager);
        let mut t = tools::defs(self.api.cfg.eager, !self.sub);
        t.as_array_mut().unwrap().extend(defs);
        t.as_array_mut().unwrap().extend(tools::custom_defs(&self.tctx.cwd));
        self.tools = t;
        self.mcp_note = note;
    }

    /// Background work finished while idle: the model hears about it and
    /// goes on, as if the user had passed the news along.
    pub fn wake(&mut self, emit: Emit) {
        self.cancel.store(false, Relaxed);
        let notes = finished_work();
        if !notes.is_empty() {
            self.push("user", notes);
            self.run(emit);
            self.save();
        }
        emit(Ev::Done);
    }

    /// Take the ctrl+enter messages waiting for this turn.
    fn steered(&mut self, emit: Emit) -> Option<Vec<Value>> {
        let t = std::mem::take(&mut *self.steer.lock().unwrap()).join("\n\n");
        if t.is_empty() {
            return None;
        }
        emit(Ev::Steered(t.clone()));
        self.goal = format!("{} / then: {}", self.goal, t.chars().take(300).collect::<String>());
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
        let shown = self.shown_model();
        let ctx = self.models.iter().find(|m| m.id == shown).and_then(|m| m.ctx).or_else(|| self.api.local_ctx(&self.api.cfg.model));
        let cap = self.api.cfg.compact_cap;
        self.api.cfg.compact_at = ctx.map_or(cap, |c| (c * 4 / 5).min(cap));
    }

    /// The model as the user sees it: "provider:model" off the default provider.
    /// The settings tool: this session's harness settings, read or changed
    /// by the model itself. Keys, endpoints and permissions aren't among them.
    fn settings(&mut self, i: &Value, emit: Emit) -> (bool, String) {
        let mut errs = vec![];
        if let Some(e) = i["effort"].as_str() {
            match e {
                "low" | "medium" | "high" | "xhigh" | "max" => self.api.cfg.effort = Some(e.into()),
                "default" => self.api.cfg.effort = None,
                _ => errs.push(format!("effort `{e}`: use low, medium, high, xhigh, max or default")),
            }
            self.api.reset_thread();
        }
        if let Some(m) = i["model"].as_str().filter(|m| !m.is_empty()) {
            self.set_model(m.into(), emit);
        }
        if let Some(n) = i["compact_at"].as_u64() {
            self.api.cfg.compact_at = n.clamp(8_000, 2_000_000);
            self.api.cfg.compact_auto = false;
        }
        if let Some(n) = i["output_cap"].as_u64() {
            tools::OUTPUT_CAP.store(n.clamp(2_000, 200_000) as usize, Relaxed);
        }
        if let Some(n) = i["read_lines"].as_u64() {
            tools::READ_LINES.store(n.clamp(50, 10_000) as usize, Relaxed);
        }
        if let Some(m) = i["subagent_model"].as_str() {
            self.api.cfg.subagent_model = (!m.is_empty() && m != "default").then(|| m.to_string());
        }
        if let Some(n) = i["reminder_every"].as_u64() {
            self.reminder_every = n.min(1000) as u32;
        }
        emit(Ev::Stats(self.stats()));
        let now = format!(
            "model {} · effort {} · compact_at {}k · output_cap {} chars · read_lines {} · subagent_model {} · reminder_every {}",
            self.shown_model(),
            self.api.cfg.effort.as_deref().unwrap_or("default"),
            self.api.cfg.compact_at / 1000,
            tools::OUTPUT_CAP.load(Relaxed),
            tools::READ_LINES.load(Relaxed),
            self.api.cfg.subagent_model.as_deref().unwrap_or("default"),
            self.reminder_every
        );
        if errs.is_empty() { (true, now) } else { (false, format!("{}\n{now}", errs.join("\n"))) }
    }

    /// "[atom: you are X via Y …]": the model, its provider and context, and
    /// the models it can give agents and tasks, grouped by provider.
    fn awareness(&mut self) -> Option<String> {
        let key = (self.shown_model(), self.models.len());
        if self.told.as_ref() == Some(&key) {
            return None;
        }
        self.told = Some(key);
        let host = |url: &str| url.split("://").nth(1).unwrap_or(url).split('/').next().unwrap_or("").to_string();
        let name = |owner: &str| if owner == "default" { host(&self.home.base_url) } else { owner.to_string() };
        let mut s = format!("[atom: you are {} via {}", self.api.cfg.model, name(&self.current));
        if let Some(c) = self.models.iter().find(|m| m.id == self.shown_model()).and_then(|m| m.ctx) {
            s += &format!(", context window {}k tokens", c / 1000);
        }
        s += &format!(", and the conversation is compacted at {}k", self.api.cfg.compact_at / 1000);
        if !self.models.is_empty() {
            let mut groups: Vec<(String, Vec<String>)> = vec![];
            for m in &self.models {
                let (o, bare) = (self.owner(&m.id), providers::split(&m.id, &self.providers).1.to_string());
                match groups.iter_mut().find(|g| g.0 == o) {
                    Some(g) => g.1.push(bare),
                    None => groups.push((o, vec![bare])),
                }
            }
            let mut left = 80;
            let parts: Vec<String> = groups
                .iter()
                .map(|(o, ids)| {
                    let shown: Vec<&str> = ids.iter().take(left).map(String::as_str).collect();
                    left -= shown.len();
                    let more = if ids.len() > shown.len() { format!(" (+{} more)", ids.len() - shown.len()) } else { String::new() };
                    format!("{}: {}{more}", name(o), shown.join(", "))
                })
                .collect();
            s += &format!(". Models you can give agents and tasks (model: \"name\"; atom finds the provider): {}", parts.join("; "));
        }
        Some(s + "]")
    }

    fn shown_model(&self) -> String {
        if self.current == "default" {
            self.api.cfg.model.clone()
        } else {
            format!("{}:{}", self.current, self.api.cfg.model)
        }
    }

    fn owner(&self, id: &str) -> String {
        providers::owner(id, &self.providers).to_string()
    }

    pub fn set_providers(&mut self, list: Vec<Provider>) {
        self.providers = list;
    }

    /// Switch model. "provider:model" moves to that provider, rebuilt from the
    /// config with its endpoint and key; a plain id means the default provider.
    /// A partial name ("sonnet") picks the first match of that provider, which
    /// on Anthropic is the newest.
    pub fn set_model(&mut self, m: String, emit: Emit) {
        let (target, _) = providers::split(&m, &self.providers);
        let bare = |id: &str| providers::split(id, &self.providers).1.to_string();
        let hit = match target {
            // "provider:model": that provider's list.
            Some(p) => {
                let p = p.name.clone();
                self.models.iter().find(|x| x.id == m).or_else(|| self.models.iter().find(|x| x.id.contains(&m) && self.owner(&x.id) == p))
            }
            // A plain name: whichever provider lists it, the current one first, then the default.
            None => {
                let rank = |id: &str| {
                    let o = self.owner(id);
                    (o != self.current, o != "default")
                };
                self.models
                    .iter()
                    .filter(|x| bare(&x.id) == m)
                    .min_by_key(|x| rank(&x.id))
                    .or_else(|| self.models.iter().filter(|x| bare(&x.id).contains(&m)).min_by_key(|x| rank(&x.id)))
            }
        };
        let id = hit.map_or(m.clone(), |x| x.id.clone());
        let (_, plain) = providers::split(&id, &self.providers);
        let plain = plain.to_string();
        let owner = self.owner(&id);
        if owner != self.current {
            let cfg = match owner.as_str() {
                "default" => Some(self.home.clone()),
                name => self.providers.iter().find(|p| p.name == name).and_then(|p| config::for_provider(&self.home.raw, p)),
            };
            let Some(cfg) = cfg else {
                return emit(Ev::Info(format!("no provider {owner}; try /providers")));
            };
            let key = std::mem::take(&mut self.api.cache_key);
            self.api = Api::new(cfg);
            self.api.cache_key = key;
            self.current = owner;
        }
        self.api.cfg.model = plain;
        self.api.reset_thread();
        self.fit_context();
        emit(Ev::Model(self.shown_model()));
        emit(Ev::Stats(self.stats()));
    }

    pub fn set_config(&mut self, c: Config, emit: Emit) {
        let key = std::mem::take(&mut self.api.cache_key);
        self.tctx.search_key = c.search_key.clone();
        self.home = c.clone();
        self.current = "default".into();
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
        let mut rounds = 0;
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
            let mut ex = Exec::new(self.tctx.clone(), self.cancel.clone(), self.auto.clone(), sub, None);
            (ex.who, ex.providers) = (self.who.clone(), self.providers.clone());
            ex.parent = (!self.sub).then(|| self.api.cfg.clone());
            if !self.sub {
                ex.home = Some(self.home.clone());
                ex.models = self.models.iter().map(|m| m.id.clone()).collect();
            }
            let r = match self.call(emit, Some(&mut ex)) {
                Ok(r) => r,
                Err(e) => {
                    ex.pump(emit, true);
                    if e == INTERRUPTED {
                        self.interrupted = true;
                        return emit(Ev::Info("interrupted".into()));
                    }
                    // A subagent's model was rejected (listed but not served,
                    // or made up): carry on with the parent's model.
                    if model_rejected(&e) {
                        if let Some(cfg) = self.fallback.take() {
                            let note = format!("[atom: model {} failed ({}); this ran on {} instead]", self.api.cfg.model, e.chars().take(120).collect::<String>(), cfg.model);
                            emit(Ev::Info(note.clone()));
                            self.fell_back = Some(note);
                            self.api = Api::new(cfg);
                            continue;
                        }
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
            let replied = !r.content.is_empty();
            if replied {
                self.push("assistant", r.content);
            }
            // A forked task starts from this request as it was sent (so it hits
            // the same cache); copied only when a fork is asked for.
            if !self.sub && calls.iter().any(|c| (c["name"] == "task" || c["name"] == "agent") && c["input"]["fork"] == true) {
                let n = self.msgs.len() - replied as usize;
                let system = self.system.clone() + &self.mcp_note;
                let (tools, msgs, model) = (self.tools.clone(), self.msgs[..n].to_vec(), self.api.cfg.model.clone());
                ex.fork = Some(Arc::new(Snapshot { system, tools, msgs, mcp: self.mcp, model }));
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
                if name == "settings" && !self.sub {
                    let (ok, out) = self.settings(&c["input"], emit);
                    ex.finish(c, ok, out, emit);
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
                } else {
                    ex.settle(c, emit);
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
                                out += "\n[atom: this exact call has now failed 3 times. Change approach instead of retrying; if you're blocked, say so.]";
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
            // Long turns drift: every 20 rounds, the request again, word for word.
            rounds += 1;
            if !self.sub && self.reminder_every > 0 && rounds % self.reminder_every == 0 && !self.goal.is_empty() {
                let note = format!("[atom: {rounds} tool rounds into this turn. The request you're working on: «{}». Stay on it: don't widen the scope, and stop once it's done.]", self.goal);
                self.push("user", vec![text(note)]);
            }
            self.save();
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
    ["<summary>", "<user-messages>", "<files>", "[The user interrupted", "[background job", "[background subagent", "[This conversation was started in", "[contents of ", "Continue the task from where", "[atom:"]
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

/// A session's scratchpad: in the temp dir (/tmp), per user and session.
fn scratch_dir(session: &Path) -> PathBuf {
    let user = std::env::var("USER").or_else(|_| std::env::var("USERNAME")).unwrap_or_else(|_| "user".into());
    std::env::temp_dir().join(format!("atom-{user}")).join(session.file_name().unwrap_or_default())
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

/// The config that serves `model` for a subagent: the provider its prefix
/// names, else the provider whose model list has it (the session may be on
/// another provider right now), else the current one.
pub fn resolve_model(model: &str, cur: &Config, home: Option<&Config>, providers: &[Provider], models: &[String]) -> Result<Config, String> {
    let base = home.unwrap_or(cur);
    let on = |p: &Provider, m: &str| -> Result<Config, String> {
        let mut c = if p.name == "default" { base.clone() } else { config::for_provider(&base.raw, p).ok_or_else(|| format!("can't use provider {}", p.name))? };
        c.model = m.to_string();
        Ok(c)
    };
    if let (Some(p), rest) = providers::split(model, providers) {
        return on(p, rest);
    }
    // Discovered ids: the default provider's plain, the others' as "name:id".
    if models.iter().any(|m| m == model) {
        let mut c = base.clone();
        c.model = model.to_string();
        return Ok(c);
    }
    if let Some(p) = providers.iter().find(|p| models.iter().any(|m| *m == format!("{}:{model}", p.name))) {
        return on(p, model);
    }
    let mut c = cur.clone();
    c.model = model.to_string();
    Ok(c)
}

/// A provider error rejecting the model itself (unknown, not served).
fn model_rejected(e: &str) -> bool {
    let l = e.to_lowercase();
    ["HTTP 400", "HTTP 403", "HTTP 404", "HTTP 422"].iter().any(|c| e.starts_with(c))
        && l.contains("model")
        && (e.starts_with("HTTP 404") || ["not found", "not available", "does not exist", "unknown", "invalid", "unsupported", "not supported", "no such", "not allowed", "no access"].iter().any(|p| l.contains(p)))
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
        "{SYSTEM}\n\nEnvironment: cwd {} · repo root {} · {} · commands run in {} · {y}-{m:02}-{d:02}{git}",
        cwd.display(),
        root.display(),
        std::env::consts::OS,
        tools::shell().2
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
fn subagent(cfg: Config, prompt: &str, ctx: Ctx, cancel: Arc<AtomicBool>, auto: Arc<AtomicBool>, fork: Option<&Snapshot>, parent: Option<Config>, tail: &dyn Fn(String)) -> (bool, String) {
    // turn() appends the prompt to the forked history's last user message.
    let prompt = if fork.is_some() { format!("{FORK}\n\n{prompt}") } else { prompt.to_string() };
    let mut a = Agent::ephemeral(cfg, ctx.fork(), auto, cancel, fork);
    a.fallback = parent.filter(|p| p.model != a.api.cfg.model || p.base_url != a.api.cfg.base_url);
    let (mut last, mut err, mut steps) = (String::new(), None, 0);
    a.turn(prompt, &mut |e| match e {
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
        _ => (true, last.trim().to_string() + &usage + &a.fell_back.map_or(String::new(), |n| format!("\n{n}"))),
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
            raw: Value::Null,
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
        Agent::ephemeral(cfg, ctx, Arc::new(AtomicBool::new(true)), Arc::default(), None)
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

    /// Tests with a main agent share the global background-work registry
    /// (one can pick up another's finished report), so they run one at a time.
    static SERIAL: Mutex<()> = Mutex::new(());

    /// A main agent (not a subagent): it has the `task` tool.
    fn parent(cfg: Config, name: &str) -> Agent {
        let mut a = agent(cfg, name);
        a.sub = false;
        a.push("user", vec![text("explore".into())]);
        a
    }

    fn task_call(input: &str) -> String {
        sse(json!({"tool_calls": [{"index": 0, "id": "t1", "type": "function", "function": {"name": "task", "arguments": input}}]}), "tool_calls")
    }

    #[test]
    fn task_report_returns_to_the_parent_over_openai() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let (cfg, bodies) = mock(|n, _| match n {
            1 => (200, task_call("{\"prompt\":\"look around\"}")),
            2 => (200, sse(json!({"content": "sub report"}), "stop")),
            _ => (200, sse(json!({"content": "done"}), "stop")),
        });
        let mut a = parent(cfg, "task");
        let mut errors = vec![];
        a.run(&mut |e| {
            if let Ev::Error(e) = e {
                errors.push(e)
            }
        });
        assert!(errors.is_empty(), "{errors:?}");
        let b = bodies.lock().unwrap();
        assert_eq!(b.len(), 3);
        assert!(b[1]["messages"].to_string().contains("look around"));
        assert!(b[2]["messages"].to_string().contains("sub report"));
    }

    #[test]
    fn fork_starts_from_the_parent_request() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let (cfg, bodies) = mock(|n, _| match n {
            1 => (200, task_call("{\"prompt\":\"check the parser\",\"fork\":true}")),
            2 => (200, sse(json!({"content": "fork report"}), "stop")),
            _ => (200, sse(json!({"content": "done"}), "stop")),
        });
        let mut a = parent(cfg, "fork");
        a.run(&mut |_| {});
        let b = bodies.lock().unwrap();
        let (p, f) = (b[0]["messages"].as_array().unwrap(), b[1]["messages"].as_array().unwrap());
        // Same system, same tools, and the parent's messages up to its last user message.
        assert_eq!(b[0]["tools"], b[1]["tools"]);
        assert_eq!(f.len(), p.len());
        assert_eq!(f[..p.len() - 1], p[..p.len() - 1]);
        assert_eq!(f[0], p[0]);
        // The last user message keeps the parent's text and gains the fork note and task.
        let last = f[p.len() - 1].to_string();
        assert!(last.contains("explore") && last.contains("[You are a fork of the main agent") && last.contains("check the parser"), "{last}");
        assert!(b[2]["messages"].to_string().contains("fork report"));
    }

    #[test]
    fn parallel_calls_keep_order_on_the_same_file() {
        let edit = |id: &str, f: &str, o: &str, n: &str| json!({"index": 0, "id": id, "type": "function", "function": {"name": "edit", "arguments": json!({"path": f, "old_string": o, "new_string": n}).to_string()}});
        let (cfg, _) = mock(move |n, _| match n {
            // Two edits to f.txt (the second needs the first) and one to g.txt, in one step.
            1 => (200, {
                let calls = [edit("e1", "f.txt", "a", "b"), edit("e2", "g.txt", "x", "y"), edit("e3", "f.txt", "b", "c")];
                let mut s = String::new();
                for (k, mut c) in calls.into_iter().enumerate() {
                    c["index"] = k.into();
                    s += &format!("data: {}\n\n", json!({"choices": [{"index": 0, "delta": {"tool_calls": [c]}}]}));
                }
                s + &sse(json!({}), "tool_calls")
            }),
            _ => (200, sse(json!({"content": "done"}), "stop")),
        });
        let mut a = agent(cfg, "order");
        fs::write(a.tctx.cwd.join("f.txt"), "a").unwrap();
        fs::write(a.tctx.cwd.join("g.txt"), "x").unwrap();
        a.push("user", vec![text("go".into())]);
        a.run(&mut |_| {});
        assert_eq!(fs::read_to_string(a.tctx.cwd.join("f.txt")).unwrap(), "c");
        assert_eq!(fs::read_to_string(a.tctx.cwd.join("g.txt")).unwrap(), "y");
        // Writes on different files don't clash; same file and commands do.
        let (r, w, w2) = (Use::Read("/f".into()), Use::Write("/f".into()), Use::Write("/g".into()));
        assert!(clash(&w, &r) && clash(&r, &w) && clash(&w, &Use::Opaque) && !clash(&w, &w2) && !clash(&r, &Use::Opaque));
    }

    #[test]
    fn background_subagent_reports_wake_the_model() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let (cfg, bodies) = mock(|n, b| {
            let all = b["messages"].to_string();
            if n == 1 {
                return (200, task_call("{\"prompt\":\"long research\",\"background\":true}"));
            }
            if all.contains("long research") && !all.contains("started in the background") {
                return (200, sse(json!({"content": "bg report: found it"}), "stop"));
            }
            (200, sse(json!({"content": "ok"}), "stop"))
        });
        let mut a = parent(cfg, "bg");
        a.run(&mut |_| {});
        // The call returned at once; the report arrives on its own.
        let t = std::time::Instant::now();
        let reported = || AGENTS.lock().unwrap().iter().any(|a| a.report.is_some() && !a.reported);
        while !reported() && t.elapsed() < Duration::from_secs(5) {
            thread::sleep(Duration::from_millis(20));
        }
        assert!(news());
        a.wake(&mut |_| {});
        let last = bodies.lock().unwrap().last().unwrap()["messages"].to_string();
        assert!(last.contains("[background subagent") && last.contains("bg report: found it"), "{last}");
    }

    /// A provider that answers with the gist of the last user message.
    fn echo_provider() -> (Config, Bodies) {
        mock(|_, b| {
            let last = b["messages"].as_array().unwrap().iter().rev().find(|m| m["role"] == "user").unwrap()["content"].to_string();
            let gist: String = last.chars().filter(|c| c.is_alphanumeric() || *c == ' ').take(60).collect();
            (200, sse(json!({"content": format!("report: {gist}")}), "stop"))
        })
    }

    fn spawner(cfg: &Config, providers: Vec<Provider>) -> crate::team::Spawn {
        let d = std::env::temp_dir().join(format!("atom-team-ctx-{}", std::process::id()));
        fs::create_dir_all(&d).unwrap();
        let mut ctx = Ctx::new(d.clone());
        ctx.spill = d;
        crate::team::Spawn { cfg: cfg.clone(), ctx, auto: Arc::new(AtomicBool::new(true)), providers, fork: None, parent: Some(cfg.clone()), home: None, models: vec![] }
    }

    /// Collect main's news until `want` matches or time runs out.
    fn main_hears(want: &dyn Fn(&str) -> bool) -> String {
        let (mut all, t) = (String::new(), std::time::Instant::now());
        while !want(&all) && t.elapsed() < Duration::from_secs(10) {
            all += &crate::team::take_main().join("\n");
            thread::sleep(Duration::from_millis(20));
        }
        all
    }

    #[test]
    fn teams_message_vote_pause_and_survive_a_restart() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let (cfg, bodies) = echo_provider();
        let dir = std::env::temp_dir().join(format!("atom-team-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        crate::team::attach(&dir);
        let no = AtomicBool::new(false);
        let act = |who: &str, i: Value| crate::team::act(who, &i, Some(spawner(&cfg, vec![])), &no);
        assert!(act("main", json!({"action": "spawn", "name": "ann", "prompt": "audit parser"})).0);
        assert!(act("main", json!({"action": "spawn", "name": "bob", "prompt": "write tests"})).0);
        let got = main_hears(&|s| s.contains("agent ann reports") && s.contains("agent bob reports"));
        assert!(got.contains("audit parser") && got.contains("write tests"), "{got}");
        // Teammates can't spawn; they can message each other and main.
        assert!(!act("ann", json!({"action": "spawn", "name": "x", "prompt": "y"})).0);
        assert!(act("ann", json!({"action": "message", "to": "bob", "text": "check the lexer too"})).0);
        let got = main_hears(&|s| s.contains("agent bob reports"));
        assert!(got.contains("check the lexer too"), "{got}");
        assert!(bodies.lock().unwrap().iter().any(|b| b["messages"].to_string().contains("[message from ann] check the lexer too")));
        assert!(act("ann", json!({"action": "message", "to": "main", "text": "parser looks fine"})).0);
        assert!(main_hears(&|s| s.contains("parser looks fine")).contains("[atom: message from ann]"));
        // A vote: bob votes on ann's proposal, main gets the tally and decides.
        let (_, out) = act("ann", json!({"action": "propose", "text": "switch to a table-driven lexer"}));
        assert!(out.contains("proposal 1 sent to 1 voter"), "{out}");
        assert!(act("bob", json!({"action": "vote", "id": 1, "approve": true, "text": "faster"})).0);
        let got = main_hears(&|s| s.contains("tally"));
        assert!(got.contains("proposal 1 tally: 1 for, 0 against") && got.contains("bob: for faster"), "{got}");
        assert!(act("main", json!({"action": "decide", "id": 1, "accept": true, "text": "go ahead"})).0);
        // Both hear the decision and report on it.
        let got = main_hears(&|s| s.matches("main accepted proposal 1").count() >= 2);
        assert!(got.matches("main accepted proposal 1").count() == 2, "{got}");
        // Pause, resume, stop.
        assert!(act("main", json!({"action": "pause", "name": "bob"})).0);
        assert!(crate::team::list().contains("bob · m · paused"));
        assert!(act("main", json!({"action": "resume", "name": "bob"})).0);
        assert!(main_hears(&|s| s.contains("agent bob reports")).contains("resumed"));
        assert!(act("main", json!({"action": "stop", "name": "bob"})).0);
        thread::sleep(Duration::from_millis(100));
        assert!(crate::team::list().contains("bob · m · stopped"));
        // A restart: saved agents come back paused, main hears once, and they resume from disk.
        assert!(act("main", json!({"action": "message", "to": "ann", "text": "keep going"})).0);
        crate::team::attach(&dir);
        let note = crate::team::take_main().join("\n");
        assert!(crate::team::list().contains("ann · m · paused"), "{}", crate::team::list());
        assert!(note.contains("agents from before the restart") || crate::team::list().contains("ann"), "{note}");
        let before = bodies.lock().unwrap().len();
        assert!(act("main", json!({"action": "resume", "name": "ann"})).0);
        let got = main_hears(&|s| s.contains("agent ann reports"));
        assert!(got.contains("agent ann reports"), "{got}");
        let b = bodies.lock().unwrap();
        // Its saved conversation came back with it.
        assert!(b.len() > before && b.last().unwrap()["messages"].to_string().contains("audit parser"));
        drop(b);
        crate::team::attach(&std::env::temp_dir());
    }

    #[test]
    fn team_agents_can_run_on_another_provider() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let (mut cfg, main_bodies) = echo_provider();
        let (other, other_bodies) = echo_provider();
        cfg.raw = json!({"auth": "openai", "base_url": cfg.base_url, "api_key": "x", "model": "m"});
        let p = Provider { name: "other".into(), auth: crate::config::Auth::OpenAI, base_url: other.base_url.clone(), api_key: "y".into(), source: "test".into(), env_var: None };
        let dir = std::env::temp_dir().join(format!("atom-team2-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        crate::team::attach(&dir);
        let (ok, out) = crate::team::act("main", &json!({"action": "spawn", "name": "far", "prompt": "elsewhere", "model": "other:big-model"}), Some(spawner(&cfg, vec![p])), &AtomicBool::new(false));
        assert!(ok && out.contains("other:big-model"), "{out}");
        main_hears(&|s| s.contains("agent far reports"));
        let b = other_bodies.lock().unwrap();
        assert!(b.iter().any(|x| x["model"] == "big-model"), "the other provider got no request");
        assert!(main_bodies.lock().unwrap().is_empty());
        drop(b);
        crate::team::attach(&std::env::temp_dir());
    }

    #[test]
    fn a_rejected_subagent_model_falls_back_to_the_parents() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let (cfg, bodies) = mock(|_, b| {
            if b["model"] == "paws/deepseek-v4.1-flash-1017" {
                return (404, json!({"error": {"message": "model: paws/deepseek-v4.1-flash-1017 is not available on the backend"}}).to_string());
            }
            // The subagent's conversation starts with its task.
            let sub = b["messages"][1]["content"].to_string().contains("look around");
            if !sub && b["messages"].as_array().unwrap().len() <= 2 {
                return (200, task_call("{\"prompt\":\"look around\",\"model\":\"paws/deepseek-v4.1-flash-1017\"}"));
            }
            (200, sse(json!({"content": "found it"}), "stop"))
        });
        let mut a = parent(cfg, "fallback");
        a.run(&mut |_| {});
        let b = bodies.lock().unwrap();
        // Parent → task on the rejected model (404) → retried on the parent's → parent continues.
        let models: Vec<&str> = b.iter().map(|x| x["model"].as_str().unwrap_or("")).collect();
        assert_eq!(models, ["m", "paws/deepseek-v4.1-flash-1017", "m", "m"]);
        let last = b.last().unwrap()["messages"].to_string();
        assert!(last.contains("found it") && last.contains("failed") && last.contains("ran on m instead"), "{last}");
    }

    #[test]
    fn subagent_models_run_where_they_are_listed() {
        // The session is on the Claude login; paws/… is a model of the default (overspend-like) provider.
        let (mut home, _) = mock(|_, _| (200, String::new()));
        home.base_url = "https://proxy.example/v1".into();
        home.raw = json!({"auth": "openai", "base_url": home.base_url, "api_key": "k", "model": "anthropic/claude-fable-5"});
        let claude = Provider { name: "claude".into(), auth: crate::config::Auth::Claude, base_url: "https://api.anthropic.com".into(), api_key: String::new(), source: "test".into(), env_var: None };
        let cur = crate::config::for_provider(&home.raw, &claude).unwrap();
        let providers = vec![claude];
        let models: Vec<String> = ["paws/deepseek-v4.1-flash-1017", "anthropic/claude-fable-5", "claude:claude-opus-5-5"].map(String::from).to_vec();
        let r = |m: &str| resolve_model(m, &cur, Some(&home), &providers, &models).unwrap();
        let c = r("paws/deepseek-v4.1-flash-1017");
        assert_eq!((c.base_url.as_str(), c.model.as_str()), ("https://proxy.example/v1", "paws/deepseek-v4.1-flash-1017"));
        assert_eq!(r("claude-opus-5-5").base_url, "https://api.anthropic.com");
        assert_eq!(r("claude:claude-opus-5-5").model, "claude-opus-5-5");
        // Unknown: the current provider (and the fallback catches a rejection).
        assert_eq!(r("made-up").base_url, "https://api.anthropic.com");
        assert!(model_rejected("HTTP 404: model: paws/deepseek-v4.1-flash-1017 (api.anthropic.com)"));
        assert!(!model_rejected("HTTP 404: not found (example.com)"));
    }

    #[test]
    fn plain_model_names_find_their_provider() {
        let (cfg, _) = mock(|_, _| (200, String::new()));
        let mut a = agent(cfg, "names");
        a.home.raw = json!({"auth": "openai", "base_url": a.home.base_url, "api_key": "k", "model": "m"});
        a.providers = vec![Provider { name: "claude".into(), auth: crate::config::Auth::Claude, base_url: "https://api.anthropic.com".into(), api_key: String::new(), source: "test".into(), env_var: None }];
        a.models = ["paws/deepseek-v4.1-flash-1017", "claude:claude-opus-5-5", "claude:claude-haiku-5-5"].map(|id| ModelInfo { id: id.into(), ctx: None }).to_vec();
        let on = |a: &Agent| (a.current.clone(), a.api.cfg.model.clone());
        a.set_model("claude-opus-5-5".into(), &mut |_| {});
        assert_eq!(on(&a), ("claude".into(), "claude-opus-5-5".into()));
        a.set_model("paws/deepseek-v4.1-flash-1017".into(), &mut |_| {});
        assert_eq!(on(&a), ("default".into(), "paws/deepseek-v4.1-flash-1017".into()));
        a.set_model("haiku".into(), &mut |_| {});
        assert_eq!(on(&a), ("claude".into(), "claude-haiku-5-5".into()));
        assert_eq!(a.api.cfg.base_url, "https://api.anthropic.com");
    }

    #[test]
    fn the_model_knows_itself_and_what_it_can_orchestrate() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let (cfg, _) = mock(|_, _| (200, String::new()));
        let mut a = agent(cfg, "aware");
        a.sub = false;
        a.home.raw = json!({"auth": "openai", "base_url": a.home.base_url, "api_key": "k", "model": "m"});
        a.providers = vec![Provider { name: "claude".into(), auth: crate::config::Auth::Claude, base_url: "https://api.anthropic.com".into(), api_key: String::new(), source: "test".into(), env_var: None }];
        a.models = [("m", Some(200_000)), ("paws/deepseek", None), ("claude:claude-opus-5-5", None)].map(|(id, ctx)| ModelInfo { id: id.into(), ctx }).to_vec();
        let last = |a: &Agent| a.msgs.last().unwrap()["content"].to_string();
        a.push("user", vec![text("hi".into())]);
        let first = last(&a);
        assert!(first.contains("you are m via 127.0.0.1") && first.contains("context window 200k"), "{first}");
        assert!(first.contains("paws/deepseek") && first.contains("claude: claude-opus-5-5"), "{first}");
        // Not repeated while nothing changed…
        a.push("assistant", vec![text("hello".into())]);
        a.push("user", vec![text("again".into())]);
        assert!(!last(&a).contains("you are"));
        // …but told again after a switch.
        a.set_model("claude-opus-5-5".into(), &mut |_| {});
        a.push("assistant", vec![text("ok".into())]);
        a.push("user", vec![text("go".into())]);
        assert!(last(&a).contains("you are claude-opus-5-5 via claude"), "{}", last(&a));
    }

    #[test]
    fn long_turns_get_the_request_again() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let (cfg, bodies) = mock(|n, _| {
            if n <= 21 {
                let call = json!({"index": 0, "id": format!("c{n}"), "type": "function", "function": {"name": "glob", "arguments": "{\"pattern\":\"*.none\"}"}});
                return (200, sse(json!({"tool_calls": [call]}), "tool_calls"));
            }
            (200, sse(json!({"content": "done"}), "stop"))
        });
        let mut a = agent(cfg, "drift");
        a.sub = false;
        a.turn("rename the config loader".into(), &mut |_| {});
        let b = bodies.lock().unwrap();
        let reminded: Vec<usize> = b.iter().enumerate().filter(|(_, x)| x["messages"].to_string().contains("20 tool rounds into this turn")).map(|(i, _)| i).collect();
        assert_eq!(reminded.first(), Some(&20), "the 21st request carries the reminder");
        assert!(b[20]["messages"].to_string().contains("«rename the config loader»"));
    }

    #[test]
    fn settings_change_the_session() {
        let (cfg, _) = mock(|_, _| (200, String::new()));
        let mut a = agent(cfg, "settings");
        a.sub = false;
        let (ok, out) = a.settings(&json!({"effort": "low", "compact_at": 50_000, "reminder_every": 0, "subagent_model": "cheap"}), &mut |_| {});
        assert!(ok, "{out}");
        assert!(out.contains("effort low") && out.contains("compact_at 50k") && out.contains("subagent_model cheap") && out.contains("reminder_every 0"), "{out}");
        assert_eq!((a.api.cfg.compact_auto, a.reminder_every), (false, 0));
        let (ok, out) = a.settings(&json!({"effort": "extreme"}), &mut |_| {});
        assert!(!ok && out.contains("effort `extreme`"));
    }

    #[test]
    fn the_main_agent_sees_and_corrects_its_agents() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        // The agent fails three reads in a row, then reports.
        let (cfg, _) = mock(|_, b| {
            let all = b["messages"].to_string();
            let fails = all.matches("No such file").count();
            if all.contains("main redirects you") {
                return (200, sse(json!({"content": "switched to the new plan"}), "stop"));
            }
            if fails < 3 {
                let call = json!({"index": 0, "id": format!("r{fails}"), "type": "function", "function": {"name": "read", "arguments": "{\"path\":\"missing.txt\"}"}});
                return (200, sse(json!({"tool_calls": [call]}), "tool_calls"));
            }
            (200, sse(json!({"content": "gave up on missing.txt"}), "stop"))
        });
        let dir = std::env::temp_dir().join(format!("atom-watch-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        crate::team::attach(&dir);
        let no = AtomicBool::new(false);
        let act = |who: &str, i: Value| crate::team::act(who, &i, Some(spawner(&cfg, vec![])), &no);
        assert!(act("main", json!({"action": "spawn", "name": "rex", "prompt": "read missing.txt"})).0);
        let got = main_hears(&|s| s.contains("agent rex reports"));
        assert!(got.contains("agent rex may be stuck: its last 3 tool calls failed"), "{got}");
        let (_, w) = act("main", json!({"action": "watch", "name": "rex"}));
        assert!(w.matches("✗").count() == 3 && w.contains("→ read missing.txt"), "{w}");
        assert!(!act("rex", json!({"action": "redirect", "name": "rex", "text": "x"})).0);
        assert!(act("main", json!({"action": "redirect", "name": "rex", "text": "use README.md instead"})).0);
        assert!(main_hears(&|s| s.contains("agent rex reports")).contains("switched to the new plan"));
        crate::team::attach(&std::env::temp_dir());
    }

    #[test]
    fn civil_dates() {
        assert_eq!(super::civil(0), (1970, 1, 1));
        assert_eq!(super::civil(20_785), (2026, 11, 28));
    }
}
