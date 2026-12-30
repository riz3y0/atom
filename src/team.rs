//! Teams: persistent agents working in parallel, on any provider's models.
//! They message each other and the main agent, vote on proposals the main
//! agent then decides, can be paused, stopped and resumed by the model, and
//! survive a crash or restart: every agent's conversation and the team's
//! state are saved atomically after each step.

use crate::agent::{Agent, Ev, Snapshot};
use crate::config::{Config, write_atomic};
use crate::providers::Provider;
use crate::tools::{self, Ctx};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use std::{fs, thread};

static NEXT_THREAD_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Copy, PartialEq)]
enum Status {
    Running,
    Idle,
    Paused,
    Stopped,
}

impl Status {
    fn name(self) -> &'static str {
        match self {
            Status::Running => "running",
            Status::Idle => "idle",
            Status::Paused => "paused",
            Status::Stopped => "stopped",
        }
    }

    fn parse(s: &str) -> Status {
        match s {
            "running" => Status::Running,
            "idle" => Status::Idle,
            "stopped" => Status::Stopped,
            _ => Status::Paused,
        }
    }

    /// Takes part in messages and votes.
    fn live(self) -> bool {
        matches!(self, Status::Running | Status::Idle)
    }
}

struct Mate {
    name: String,
    model: String,
    status: Status,
    /// What it's doing now (its latest tool call), for status.
    doing: String,
    report: String,
    /// Messages for its next turn; while it runs they go to `steer` instead.
    inbox: Vec<String>,
    /// Passive notices (e.g. proposal outcomes) delivered next time it wakes without starting a turn on their own.
    passive: Vec<String>,
    steer: Arc<Mutex<Vec<String>>>,
    cancel: Arc<AtomicBool>,
    /// A thread is running its conversation, and its unique thread id.
    thread: bool,
    thread_id: u64,
    /// Bumped on pause/stop/redirect so an unwinding cancelled turn never emits a bogus report after resume.
    turn_gen: u64,
    w: Watch,
}

/// What the main agent sees when it supervises an agent.
#[derive(Default)]
struct Watch {
    /// Recent tool calls and their outcomes, one line each.
    log: std::collections::VecDeque<String>,
    /// Files it changed this turn (only from succeeded calls).
    files: Vec<String>,
    /// Tool steps this turn, and consecutive non-read failures.
    steps: u32,
    fails: u32,
    alerted: bool,
    /// Its current request was cut short to take a correction.
    redirect: bool,
}

impl Watch {
    fn note(&mut self, line: String) {
        if self.log.len() >= 40 {
            self.log.pop_front();
        }
        self.log.push_back(line);
    }
}

struct Proposal {
    id: usize,
    by: String,
    text: String,
    votes: Vec<(String, bool, String)>,
    tallied: bool,
    open: bool,
}

struct Team {
    mates: Vec<Mate>,
    /// News for the main agent: reports, messages, tallies.
    main: Vec<String>,
    /// Short lines for the UI.
    ui: Vec<String>,
    /// Told to the main agent once after a restart.
    notice: Option<String>,
    proposals: Vec<Proposal>,
    /// Normalized path -> teammate name that most recently modified it, for conflict warnings.
    file_owners: Option<HashMap<PathBuf, String>>,
    /// True while shutdown() is waiting for teammate threads to save and exit.
    shutting_down: bool,
    dir: Option<PathBuf>,
}

static TEAM: Mutex<Team> = Mutex::new(Team {
    mates: Vec::new(),
    main: Vec::new(),
    ui: Vec::new(),
    notice: None,
    proposals: Vec::new(),
    file_owners: None,
    shutting_down: false,
    dir: None,
});
static CHANGED: Condvar = Condvar::new();

fn team() -> MutexGuard<'static, Team> {
    TEAM.lock().unwrap_or_else(|e| e.into_inner())
}

/// What starting or restarting an agent needs from the main agent.
pub struct Spawn {
    pub cfg: Config,
    pub ctx: Ctx,
    pub auto: Arc<AtomicBool>,
    pub providers: Vec<Provider>,
    pub fork: Option<Arc<Snapshot>>,
    /// The main agent's own config: agents fall back to it if their model is rejected.
    pub parent: Option<Config>,
    /// The default provider's config and every discovered model id ("name:id"
    /// for other providers), to run an agent where its model lives.
    pub home: Option<Config>,
    pub models: Vec<String>,
}

pub const MATE: &str = "You are teammate {name} in a team led by the main agent. Use the agent tool to message others (to: main, a teammate's name, or all), check status, propose ideas and vote on proposals. Your final message each turn is your report to main; end your turn and new messages resume you automatically. Do your part by the shortest path with the fewest tool calls; don't widen it or re-check settled facts.";

pub fn def() -> Value {
    json!({
        "name": "agent",
        "description": "Run a team of persistent agents in parallel, on any model or provider (model: \"provider:model\"). Agents are PUSH-NOTIFIED: when an agent finishes or messages you, atom delivers its report and wakes you automatically even after your turn ends. NEVER poll status or watch in a loop or sleep waiting for agents — continue other work or end your turn cleanly and let them finish on their own. spawn {name, prompt, model?, effort?, fork?} starts one (effort: low … max, at most medium unless you say so) and returns at once; their reports and messages come to you on their own. message {to: name | main | all, text}. status {name?}: one-shot summary (never loop). watch {name}: inspect recent tool calls/changed files (use for stuck alerts or review, never to poll). redirect {name, text}: stop what it's doing now and continue with your correction. pause | resume | stop {name}. propose {text}: put an idea to a vote; vote {id, approve, text}; decide {id, accept, text} (main only) announces the outcome. models lists every model you can use, by provider.",
        "input_schema": {"type": "object", "properties": {
            "action": {"type": "string", "enum": ["spawn", "message", "status", "watch", "redirect", "pause", "resume", "stop", "propose", "vote", "decide", "models"]},
            "name": {"type": "string"}, "prompt": {"type": "string"}, "model": {"type": "string"}, "effort": {"type": "string"}, "fork": {"type": "boolean"},
            "to": {"type": "string"}, "text": {"type": "string"}, "id": {"type": "integer"},
            "approve": {"type": "boolean"}, "accept": {"type": "boolean"}
        }, "required": ["action"]},
    })
}

/// The same tool with only what an agent other than main may do.
pub fn mate_def() -> Value {
    json!({
        "name": "agent",
        "description": "Talk to your team. message {to: main | name | all, text}. status {name?}: who does what. watch {name}: an agent's recent tool calls and changed files. propose {text}: put an idea to a vote; vote {id, approve, text}. Messages to you arrive on their own: never poll.",
        "input_schema": {"type": "object", "properties": {
            "action": {"type": "string", "enum": ["message", "status", "watch", "propose", "vote"]},
            "name": {"type": "string"}, "to": {"type": "string"}, "text": {"type": "string"}, "id": {"type": "integer"}, "approve": {"type": "boolean"}
        }, "required": ["action"]},
    })
}

pub fn summary(i: &Value) -> String {
    let a = i["action"].as_str().unwrap_or("");
    let who = i["name"].as_str().or(i["to"].as_str()).unwrap_or("");
    let what = i["text"].as_str().or(i["prompt"].as_str()).unwrap_or("").lines().next().unwrap_or("");
    format!("{a} {who} {what}").trim().chars().take(120).collect()
}

/// One `agent` tool call from `who` ("main" or a teammate's name).
pub fn act(who: &str, i: &Value, spawn: Option<Spawn>) -> (bool, String) {
    let s = |k: &str| i[k].as_str().unwrap_or("").trim().to_string();
    let main = who == "main";
    let r = match i["action"].as_str().unwrap_or("") {
        "spawn" => match spawn {
            Some(sp) if main => crate::swarm::may_start().and_then(|()| start(&s("name"), &s("prompt"), &s("model"), &s("effort"), i["fork"] == true, sp)),
            _ => Err("only the main agent can spawn agents; message main if you need help".into()),
        },
        "message" => deliver(who, &s("to"), &s("text")),
        "status" => Ok(status(&s("name"))),
        "watch" => watch(&s("name")),
        "redirect" if main => redirect(&s("name"), &s("text")),
        "redirect" => Err("only the main agent redirects agents; message them instead".into()),
        "pause" | "stop" if !main => Err("only the main agent can pause or stop agents".into()),
        "pause" => halt(&s("name"), Status::Paused),
        "stop" => halt(&s("name"), Status::Stopped),
        "resume" => match spawn {
            Some(sp) if main => resume(&s("name"), sp),
            _ => Err("only the main agent can resume agents".into()),
        },
        "propose" => propose(who, &s("text")),
        "vote" => vote(who, i["id"].as_u64().unwrap_or(0) as usize, i["approve"] == true, &s("text")),
        "decide" if main => decide(i["id"].as_u64().unwrap_or(0) as usize, i["accept"] == true, &s("text")),
        "decide" => Err("only the main agent decides proposals".into()),
        "models" => match spawn {
            Some(sp) if !sp.models.is_empty() => Ok(models_by_provider(&sp)),
            _ => Err("the model list isn't available here (it loads in the background; try again shortly)".into()),
        },
        a => Err(format!("unknown action `{a}`")),
    };
    CHANGED.notify_all();
    match r {
        Ok(s) => (true, s),
        Err(e) => (false, e),
    }
}

/// Every discovered model, grouped by provider (the default's are plain ids).
fn models_by_provider(sp: &Spawn) -> String {
    let mut groups: Vec<(String, Vec<String>)> = vec![];
    for id in &sp.models {
        let (p, bare) = crate::providers::split(id, &sp.providers);
        let o = p.map_or("default".to_string(), |p| p.name.clone());
        let bare = crate::models::labelled(bare);
        match groups.iter_mut().find(|g| g.0 == o) {
            Some(g) => g.1.push(bare),
            None => groups.push((o, vec![bare])),
        }
    }
    groups.iter().map(|(o, ids)| format!("{o} ({}): {}", ids.len(), ids.join(", "))).collect::<Vec<_>>().join("\n")
}

fn find<'a>(t: &'a mut Team, name: &str) -> Option<&'a mut Mate> {
    t.mates.iter_mut().find(|m| m.name == name)
}

fn clean_name(n: &str) -> String {
    n.chars().filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_')).take(32).collect()
}

/// The agent's config: its own model, on another provider when it says so.
fn config_for(model: &str, sp: &Spawn) -> Result<Config, String> {
    let mut cfg = sp.cfg.clone();
    if let Some(f) = &sp.fork {
        cfg.model = f.model.clone();
    }
    if model.is_empty() {
        return Ok(cfg);
    }
    crate::agent::resolve_model(model, &cfg, sp.home.as_ref(), &sp.providers, &sp.models)
}

fn start(name: &str, prompt: &str, model: &str, effort: &str, fork: bool, sp: Spawn) -> Result<String, String> {
    let name = clean_name(name);
    if name.is_empty() || name == "main" || name == "all" {
        return Err("give the agent a short name (letters, digits, - or _), not main or all".into());
    }
    if prompt.is_empty() {
        return Err("give the agent a prompt".into());
    }
    let mut cfg = config_for(model, &sp)?;
    if !(fork && sp.fork.is_some()) {
        crate::agent::delegate_effort(&mut cfg, effort);
    }
    let shown = if model.is_empty() { cfg.model.clone() } else { model.to_string() };
    let fork_snap = sp.fork.as_deref().filter(|_| fork);
    let cancel = Arc::new(AtomicBool::new(false));
    let mut a = Agent::ephemeral(cfg, sp.ctx.fork_subagent(fork_snap.is_some()), sp.auto.clone(), cancel.clone(), fork_snap);
    let mate = MATE.replace("{name}", &name);
    // Its role goes in the prompt: the system prompt stays the same for the whole team (or,
    // for a fork, the parent's), and so does the cache.
    let first = if let Some(f) = fork_snap {
        a.slim_fork(f);
        format!("{}\n{mate}\n\n{prompt}", crate::agent::FORK)
    } else {
        format!("{prompt}\n\n[{mate}]")
    };
    a.who = name.clone();
    a.fallback = crate::agent::fallback_for(&a.api.cfg, sp.parent.clone());
    let steer = a.steer.clone();
    let tid = NEXT_THREAD_ID.fetch_add(1, Relaxed);
    {
        // Single lock check + insert eliminates TOCTOU duplicate-name race.
        let mut t = team();
        if t.mates.iter().any(|m| m.name == name) {
            return Err(format!("there is already an agent {name}; message it, or pick another name"));
        }
        a.persist = t.dir.as_ref().map(|d| d.join("agents").join(format!("{name}.json")));
        t.mates.push(Mate {
            name: name.clone(),
            model: shown.clone(),
            status: Status::Running,
            doing: "starting".into(),
            report: String::new(),
            inbox: vec![],
            passive: vec![],
            steer,
            cancel,
            thread: true,
            thread_id: tid,
            turn_gen: 0,
            w: Watch::default(),
        });
        save_meta(&t);
    }
    let n = name.clone();
    thread::spawn(move || work(n, tid, a, Some(first)));
    Ok(format!("agent {name} started on {shown}; it is push-notified and delivers its report automatically when finished — keep working or finish your turn, do NOT poll status/watch"))
}

struct ThreadGuard {
    name: String,
    tid: u64,
}

impl Drop for ThreadGuard {
    fn drop(&mut self) {
        let mut t = team();
        if let Some(m) = find(&mut t, &self.name) {
            if m.thread_id == self.tid {
                m.thread = false;
            }
        }
        CHANGED.notify_all();
    }
}

/// An agent's thread: a turn per batch of input, then a report to main,
/// then wait for messages (or a resume), until stopped or shutting down.
fn work(name: String, tid: u64, mut a: Agent, mut next: Option<String>) {
    let _guard = ThreadGuard { name: name.clone(), tid };
    let cwd = a.cwd().to_path_buf();
    let spill = a.spill();
    loop {
        let Some(input) = next.take().or_else(|| wait_input(&name, tid)) else { return };
        a.cancel.store(false, Relaxed);
        let my_gen = {
            let mut t = team();
            if t.shutting_down {
                return;
            }
            let Some(m) = find(&mut t, &name).filter(|m| m.thread_id == tid) else { return };
            m.status = Status::Running;
            m.doing = "waiting for a free place".into();
            (m.w.files, m.w.steps, m.w.fails, m.w.alerted) = (vec![], 0, 0, false);
            m.turn_gen
        };
        let place = crate::swarm::place(&a.cancel);
        {
            let mut t = team();
            let Some(m) = find(&mut t, &name).filter(|m| m.thread_id == tid) else { return };
            if place.is_none() {
                // Paused, stopped or redirected before it got to work: the input is still to do.
                m.inbox.insert(0, input);
                m.w.redirect = false;
                if m.status == Status::Running {
                    m.status = Status::Idle;
                }
                continue;
            }
            m.doing = "thinking".into();
        }
        let before_stats = a.stats();
        let (mut last, mut err) = (String::new(), None);
        let mut pending_files: HashMap<String, Vec<String>> = HashMap::new();
        let mut pending_tools: HashMap<String, String> = HashMap::new();
        a.turn(input, &mut |e| match e {
            Ev::TextStart => last.clear(),
            Ev::Text(t) => last.push_str(&t),
            Ev::Tool { id, name: tool, input, .. } => {
                // Clear earlier narration so a stale step-1 message is never reported on later failure.
                last.clear();
                pending_tools.insert(id.clone(), tool.clone());
                let touched = changed_files(&tool, &input);
                if !touched.is_empty() {
                    pending_files.insert(id, touched);
                }
                let mut t = team();
                if let Some(m) = find(&mut t, &name).filter(|m| m.thread_id == tid) {
                    m.doing = format!("{tool} {}", tools::summary(&tool, &input)).chars().take(100).collect();
                    m.w.steps += 1;
                    m.w.note(format!("→ {}", m.doing));
                }
            }
            Ev::ToolOut { id, ok, out } => {
                let tool_name = pending_tools.remove(&id);
                let files = pending_files.remove(&id).unwrap_or_default();
                let mut t = team();
                if !t.mates.iter().any(|m| m.name == name && m.thread_id == tid) {
                    return;
                }
                let is_read = matches!(tool_name.as_deref(), Some("read" | "grep" | "glob" | "map"));
                let mut conflict_notes = vec![];
                if ok && !files.is_empty() {
                    let active_others: Vec<String> = t
                        .mates
                        .iter()
                        .filter(|m| m.name != name && m.status != Status::Stopped)
                        .map(|m| m.name.clone())
                        .collect();
                    let owners = t.file_owners.get_or_insert_with(HashMap::new);
                    for f in &files {
                        let norm = tools::normalize_path(&cwd, f);
                        if let Some(prev) = owners.get(&norm) {
                            if prev != &name && active_others.iter().any(|o| o == prev) {
                                conflict_notes.push((f.clone(), prev.clone()));
                            }
                        }
                        owners.insert(norm, name.clone());
                    }
                }
                for (f, prev) in conflict_notes {
                    t.main.push(format!(
                        "[atom: file conflict warning: agent {name} edited {f}, which was also edited by active agent {prev}. Review both changes before combining.]"
                    ));
                    t.ui.push(format!("file conflict: {name} & {prev} both edited {f}"));
                    CHANGED.notify_all();
                }
                let Some(m) = find(&mut t, &name).filter(|m| m.thread_id == tid) else { return };
                if ok {
                    for f in files {
                        if !m.w.files.contains(&f) {
                            m.w.files.push(f);
                        }
                    }
                }
                let first: String = out.lines().find(|l| !l.trim().is_empty()).unwrap_or("").chars().take(100).collect();
                m.w.note(format!("  {} {first}", if ok { "✓" } else { "✗" }));
                if !ok {
                    m.w.fails += 1;
                } else if !is_read {
                    // Do not let an intervening read/grep/glob reset consecutive non-read failures.
                    m.w.fails = 0;
                }
                // Tell main when an agent looks stuck, once per turn.
                let why = if m.w.fails >= 3 {
                    Some(format!("its last {} tool calls failed", m.w.fails))
                } else if m.w.steps >= 40 {
                    Some(format!("{} tool steps without reporting", m.w.steps))
                } else {
                    None
                };
                if let (Some(why), false) = (why, m.w.alerted) {
                    m.w.alerted = true;
                    let doing = m.doing.clone();
                    t.main.push(format!("[atom: agent {name} may be stuck: {why}; now: {doing}. Check with agent watch, correct it with agent redirect.]"));
                    t.ui.push(format!("agent {name} may be stuck: {why}"));
                    CHANGED.notify_all();
                }
            }
            Ev::Error(e) => err = Some(e),
            _ => {}
        });
        drop(place);
        // Roll teammate token & cost usage into the main session's totals.
        let after_stats = a.stats();
        let d_fresh = after_stats.fresh.saturating_sub(before_stats.fresh);
        let d_cw = after_stats.cache_write.saturating_sub(before_stats.cache_write);
        let d_cached = after_stats.cached.saturating_sub(before_stats.cached);
        let d_out = after_stats.out.saturating_sub(before_stats.out);
        let d_reas = after_stats.reasoning.saturating_sub(before_stats.reasoning);
        let d_cost = (after_stats.cost - before_stats.cost).max(0.0);
        if d_fresh + d_cw + d_cached + d_out + d_reas > 0 {
            crate::agent::record_sub_usage(
                &a.api.cfg.model,
                crate::api::Usage {
                    input: d_fresh,
                    cache_write: d_cw,
                    cache_read: d_cached,
                    output: d_out,
                    reasoning: d_reas,
                    cost: (d_cost > 0.0).then_some(d_cost),
                },
            );
        }

        let mut t = team();
        if t.shutting_down {
            save_meta(&t);
            return;
        }
        let Some(m) = find(&mut t, &name).filter(|m| m.thread_id == tid) else { return };
        match m.status {
            Status::Stopped => {
                m.w.redirect = false;
                save_meta(&t);
                return;
            }
            Status::Paused => {
                m.w.redirect = false;
                m.doing = "paused".into();
                save_meta(&t);
                continue;
            }
            _ => {}
        }
        // Cut short by a redirect: go straight on with the correction.
        if m.w.redirect {
            m.w.redirect = false;
            m.status = Status::Idle;
            save_meta(&t);
            continue;
        }
        // If pause->resume happened while this cancelled turn was unwinding, skip emitting a bogus report.
        if m.turn_gen != my_gen {
            save_meta(&t);
            continue;
        }
        let mut report = match (last.trim(), err) {
            ("", Some(e)) => format!("(failed: {e})"),
            (r, Some(e)) => format!("(failed: {e})\npartial output:\n{r}"),
            ("", None) => "(no report)".into(),
            (r, None) => r.to_string(),
        };
        report = crate::agent::capped_report(report, &spill);
        // Its model was rejected and it ran on main's instead: say so, once.
        if let Some(n) = a.fell_back.take() {
            report += &format!("\n{n}");
        }
        if !m.w.files.is_empty() {
            report += &format!("\n[files changed: {}]", m.w.files.join(", "));
        }
        m.status = Status::Idle;
        m.doing.clear();
        m.report = report.clone();
        t.main.push(format!("[atom: agent {name} reports]\n{report}"));
        t.ui.push(format!("agent {name}: {}", report.lines().next().unwrap_or("")));
        save_meta(&t);
        CHANGED.notify_all();
    }
}

/// Block until the agent has input to act on; None once it's stopped or shutting down.
fn wait_input(name: &str, tid: u64) -> Option<String> {
    let mut t = team();
    loop {
        if t.shutting_down {
            return None;
        }
        let m = find(&mut t, name).filter(|m| m.thread_id == tid)?;
        match m.status {
            Status::Stopped => {
                save_meta(&t);
                return None;
            }
            Status::Paused => {}
            _ => {
                let mut msgs: Vec<String> = std::mem::take(&mut m.inbox);
                msgs.extend(m.steer.lock().unwrap_or_else(|e| e.into_inner()).drain(..));
                if !msgs.is_empty() {
                    let mut all = std::mem::take(&mut m.passive);
                    all.extend(msgs);
                    save_meta(&t);
                    return Some(all.join("\n\n"));
                }
            }
        }
        t = CHANGED.wait(t).unwrap_or_else(|e| e.into_inner());
    }
}

/// To one agent: into its running turn, or its next one.
fn post(m: &mut Mate, msg: String) {
    if m.status == Status::Running {
        m.steer.lock().unwrap_or_else(|e| e.into_inner()).push(msg);
    } else {
        m.inbox.push(msg);
    }
}

fn deliver(from: &str, to: &str, text: &str) -> Result<String, String> {
    if text.is_empty() {
        return Err("give the message text".into());
    }
    let mut t = team();
    let msg = format!("[message from {from}] {text}");
    let to_main = |t: &mut Team| {
        t.main.push(format!("[atom: message from {from}] {text}"));
        t.ui.push(format!("{from} → main: {}", text.lines().next().unwrap_or("")));
    };
    let out = match to {
        "main" if from == "main" => return Err("that's you".into()),
        "main" => {
            to_main(&mut t);
            "sent to main".into()
        }
        "all" => {
            let mut n = 0;
            for m in t.mates.iter_mut().filter(|m| m.name != from && m.status != Status::Stopped) {
                post(m, msg.clone());
                n += 1;
            }
            if from != "main" {
                to_main(&mut t);
                n += 1;
            }
            format!("sent to {n}")
        }
        name => {
            let m = find(&mut t, name).ok_or_else(|| format!("no agent {name}; agent status lists them"))?;
            if m.status == Status::Stopped {
                return Err(format!("{name} is stopped; resume it first"));
            }
            post(m, msg);
            format!("sent to {name} ({})", m.status.name())
        }
    };
    save_meta(&t);
    Ok(out)
}

fn status(name: &str) -> String {
    let t = team();
    if !name.is_empty() {
        return match t.mates.iter().find(|m| m.name == name) {
            Some(m) => format!(
                "{} · {} · {}{}\nlast report:\n{}",
                m.name,
                m.model,
                m.status.name(),
                if m.inbox.is_empty() { String::new() } else { format!(" · {} messages waiting", m.inbox.len()) },
                if m.report.is_empty() { "(none yet)" } else { &m.report }
            ),
            None => format!("no agent {name}"),
        };
    }
    if t.mates.is_empty() {
        return "no agents".into();
    }
    let mut out: Vec<String> = t
        .mates
        .iter()
        .map(|m| {
            let now = if m.status == Status::Running { m.doing.clone() } else { m.report.lines().next().unwrap_or("").chars().take(100).collect() };
            format!("{} · {} · {} · {now}", m.name, m.model, m.status.name())
        })
        .collect();
    for p in t.proposals.iter().filter(|p| p.open) {
        out.push(format!("proposal {} by {}: {} ({} votes)", p.id, p.by, p.text.lines().next().unwrap_or(""), p.votes.len()));
    }
    out.join("\n")
}

/// What an agent has been doing: its recent calls with outcomes and the
/// files it changed, compact enough to check often.
fn watch(name: &str) -> Result<String, String> {
    let mut t = team();
    let m = find(&mut t, name).ok_or_else(|| format!("no agent {name}"))?;
    let mut s = format!("{} · {} · {} · {} steps this turn", m.name, m.model, m.status.name(), m.w.steps);
    if !m.doing.is_empty() {
        s += &format!(" · now: {}", m.doing);
    }
    if !m.w.files.is_empty() {
        s += &format!("\nchanged: {}", m.w.files.join(", "));
    }
    if !m.inbox.is_empty() {
        s += &format!("\n{} messages waiting", m.inbox.len());
    }
    let recent: Vec<&String> = m.w.log.iter().rev().take(16).collect();
    if recent.is_empty() {
        s += &format!("\nlast report:\n{}", if m.report.is_empty() { "(none yet)" } else { &m.report });
    } else {
        s += "\nrecent:\n";
        s += &recent.into_iter().rev().cloned().collect::<Vec<_>>().join("\n");
    }
    Ok(s)
}

/// Stop what the agent is doing and have it continue with a correction.
fn redirect(name: &str, text: &str) -> Result<String, String> {
    if text.is_empty() {
        return Err("say what it should do instead".into());
    }
    let mut t = team();
    let m = find(&mut t, name).ok_or_else(|| format!("no agent {name}"))?;
    if !m.status.live() {
        return Err(format!("{name} is {}; resume it first", m.status.name()));
    }
    m.inbox.insert(0, format!("[atom: main redirects you; drop what you were doing] {text}"));
    if m.status == Status::Running {
        m.w.redirect = true;
        m.turn_gen = m.turn_gen.wrapping_add(1);
        m.cancel.store(true, Relaxed);
    }
    save_meta(&t);
    Ok(format!("{name} redirected"))
}

/// Files a tool call changes, for supervision.
fn changed_files(tool: &str, input: &Value) -> Vec<String> {
    match tool {
        "write" | "edit" => input["path"].as_str().filter(|s| !s.is_empty()).map(String::from).into_iter().collect(),
        "files" if input["op"].as_str() != Some("mkdir") => [&input["path"], &input["to"]]
            .iter()
            .filter_map(|v| v.as_str().filter(|s| !s.is_empty()).map(String::from))
            .collect(),
        "patch" => input["diff"]
            .as_str()
            .unwrap_or("")
            .lines()
            .filter_map(|l| l.strip_prefix("+++ "))
            .map(|p| p.split('\t').next().unwrap_or(p).trim())
            .filter(|p| !p.is_empty() && *p != "/dev/null")
            .map(|p| p.strip_prefix("b/").unwrap_or(p).to_string())
            .collect(),
        _ => vec![],
    }
}

fn halt(name: &str, to: Status) -> Result<String, String> {
    let mut t = team();
    let m = find(&mut t, name).ok_or_else(|| format!("no agent {name}"))?;
    if m.status == Status::Stopped {
        return Err(format!("{name} is already stopped"));
    }
    m.status = to;
    m.w.redirect = false;
    m.turn_gen = m.turn_gen.wrapping_add(1);
    m.cancel.store(true, Relaxed);
    save_meta(&t);
    Ok(format!("{name} {}; its conversation is kept, resume it any time", to.name()))
}

/// The user stops every working agent; main hears about it with the next prompt, not right now.
pub fn stop_all() -> usize {
    let mut t = team();
    let mut names = vec![];
    for m in t.mates.iter_mut().filter(|m| m.status == Status::Running) {
        m.status = Status::Stopped;
        m.w.redirect = false;
        m.turn_gen = m.turn_gen.wrapping_add(1);
        m.cancel.store(true, Relaxed);
        names.push(m.name.clone());
    }
    if !names.is_empty() {
        t.notice = Some(format!("[atom: the user stopped these agents: {}. Their conversations are kept, but don't resume them unless asked.]", names.join(", ")));
        save_meta(&t);
    }
    CHANGED.notify_all();
    names.len()
}

fn resume(name: &str, sp: Spawn) -> Result<String, String> {
    let note = "[atom: resumed; continue where you left off]".to_string();
    let mut t = team();
    let dir = t.dir.clone();
    let m = find(&mut t, name).ok_or_else(|| format!("no agent {name}"))?;
    if m.status.live() {
        return Err(format!("{name} is already {}", m.status.name()));
    }
    if m.thread {
        m.status = Status::Idle;
        m.inbox.insert(0, note);
        save_meta(&t);
        return Ok(format!("{name} resumed"));
    }
    // No thread (stopped, or from before a restart): validate and rebuild before mutating state.
    let path = dir.map(|d| d.join("agents").join(format!("{name}.json"))).ok_or("no session to resume from")?;
    let conv: Value = fs::read_to_string(&path).ok().and_then(|s| serde_json::from_str(&s).ok()).ok_or_else(|| format!("{name}'s conversation wasn't saved"))?;
    let model = m.model.clone();
    let cfg = config_for(&model, &Spawn { fork: None, ..sp.clone_parts() })?;
    let snap = Snapshot {
        system: conv["system"].as_str().unwrap_or("").into(),
        tools: conv["tools"].clone(),
        msgs: conv["msgs"].as_array().cloned().unwrap_or_default(),
        mcp: conv["mcp"].as_u64(),
        model: String::new(),
        cache_key: format!("atom-mate-{name}"),
        weight: 1.0,
    };
    let saved_ctx = conv["ctx"].as_u64().unwrap_or(0);
    m.cancel = Arc::new(AtomicBool::new(false));
    let mut a = Agent::ephemeral(cfg, sp.ctx.fork_subagent(false), sp.auto.clone(), m.cancel.clone(), Some(&snap));
    a.set_ctx_tokens(saved_ctx);
    a.who = name.to_string();
    a.fallback = crate::agent::fallback_for(&a.api.cfg, sp.parent.clone());
    a.persist = Some(path);
    m.steer = a.steer.clone();
    let tid = NEXT_THREAD_ID.fetch_add(1, Relaxed);
    m.status = Status::Idle;
    m.inbox.insert(0, note);
    m.thread = true;
    m.thread_id = tid;
    save_meta(&t);
    let n = name.to_string();
    thread::spawn(move || work(n, tid, a, None));
    Ok(format!("{name} resumed from its saved conversation"))
}

impl Spawn {
    fn clone_parts(&self) -> Spawn {
        Spawn { cfg: self.cfg.clone(), ctx: self.ctx.clone(), auto: self.auto.clone(), providers: self.providers.clone(), fork: self.fork.clone(), parent: self.parent.clone(), home: self.home.clone(), models: self.models.clone() }
    }
}

fn propose(by: &str, text: &str) -> Result<String, String> {
    if text.is_empty() {
        return Err("describe the idea in text".into());
    }
    let mut t = team();
    let id = t.proposals.len() + 1;
    t.proposals.push(Proposal { id, by: by.into(), text: text.into(), votes: vec![], tallied: false, open: true });
    let ask = format!("[atom: proposal {id} from {by}] {text}\nVote with the agent tool: action vote, id {id}, approve true or false, and a one-line reason.");
    let mut n = 0;
    for m in t.mates.iter_mut().filter(|m| m.name != by && m.status.live()) {
        post(m, ask.clone());
        n += 1;
    }
    if by != "main" {
        t.main.push(format!("[atom: proposal {id} from {by}] {text} (teammates are voting; the tally will come to you)"));
    }
    t.ui.push(format!("{by} proposes: {}", text.lines().next().unwrap_or("")));
    tally(&mut t, id);
    save_meta(&t);
    Ok(format!("proposal {id} sent to {n} voter{}", if n == 1 { "" } else { "s" }))
}

fn vote(by: &str, id: usize, approve: bool, reason: &str) -> Result<String, String> {
    let mut t = team();
    let p = t.proposals.iter_mut().find(|p| p.id == id && p.open).ok_or_else(|| format!("no open proposal {id}"))?;
    if p.by == by {
        return Err("you can't vote on your own proposal".into());
    }
    p.votes.retain(|v| v.0 != by);
    p.votes.push((by.into(), approve, reason.into()));
    tally(&mut t, id);
    save_meta(&t);
    Ok(format!("voted {} on proposal {id}", if approve { "for" } else { "against" }))
}

/// Once every live teammate (but the proposer) voted, main gets the tally.
fn tally(t: &mut Team, id: usize) {
    let voters: Vec<String> = t.mates.iter().filter(|m| m.status.live()).map(|m| m.name.clone()).collect();
    let Some(p) = t.proposals.iter_mut().find(|p| p.id == id) else { return };
    if p.tallied || !voters.iter().filter(|v| **v != p.by).all(|v| p.votes.iter().any(|x| &x.0 == v)) {
        return;
    }
    p.tallied = true;
    let yes = p.votes.iter().filter(|v| v.1).count();
    let mut s = format!("[atom: proposal {id} tally: {yes} for, {} against] {}", p.votes.len() - yes, p.text.lines().next().unwrap_or(""));
    for (who, ok, why) in &p.votes {
        s += &format!("\n- {who}: {} {why}", if *ok { "for" } else { "against" });
    }
    s += &format!("\nDecide with agent decide, id {id}.");
    t.ui.push(format!("proposal {id}: {yes} for, {} against", p.votes.len() - yes));
    t.main.push(s);
}

fn decide(id: usize, accept: bool, text: &str) -> Result<String, String> {
    let mut t = team();
    let p = t.proposals.iter_mut().find(|p| p.id == id && p.open).ok_or_else(|| format!("no open proposal {id}"))?;
    p.open = false;
    let msg = format!("[atom: main {} proposal {id}] {text}", if accept { "accepted" } else { "rejected" });
    // Steer running teammates immediately, but deliver passively to idle/paused teammates
    // so they don't burn a full LLM turn just to acknowledge a proposal decision.
    for m in t.mates.iter_mut().filter(|m| m.status != Status::Stopped) {
        if m.status == Status::Running {
            m.steer.lock().unwrap_or_else(|e| e.into_inner()).push(msg.clone());
        } else {
            m.passive.push(msg.clone());
        }
    }
    save_meta(&t);
    Ok(format!("proposal {id} {}", if accept { "accepted" } else { "rejected" }))
}

// ---- for the main agent and the UI ----

/// News waiting for the main agent.
pub fn main_news() -> bool {
    !team().main.is_empty()
}

/// Notes for the main agent: news, and once after a restart, the agents
/// that were working.
pub fn take_main() -> Vec<String> {
    let mut t = team();
    let had_main = !t.main.is_empty();
    let mut v: Vec<String> = t.notice.take().into_iter().collect();
    v.append(&mut t.main);
    if had_main {
        save_meta(&t);
    }
    v
}

pub fn running() -> usize {
    team().mates.iter().filter(|m| m.status == Status::Running).count()
}

pub fn ui_notes() -> Vec<String> {
    std::mem::take(&mut team().ui)
}

pub fn list() -> String {
    status("")
}

/// Use `dir` (a session) for the team: agents saved there come back paused,
/// and the main agent hears about the ones that were working.
pub fn attach(dir: &Path) {
    let mut t = team();
    for m in &t.mates {
        m.cancel.store(true, Relaxed);
    }
    for m in &mut t.mates {
        m.status = Status::Stopped;
    }
    CHANGED.notify_all();
    *t = Team {
        mates: vec![],
        main: vec![],
        ui: vec![],
        notice: None,
        proposals: vec![],
        file_owners: None,
        shutting_down: false,
        dir: Some(dir.to_path_buf()),
    };
    flush_meta();
    let Some(v) = fs::read_to_string(dir.join("agents").join("team.json")).ok().and_then(|s| serde_json::from_str::<Value>(&s).ok()) else { return };
    // Restore unread main queue so crash/restart never drops reports, messages, or tallies.
    t.main = v["main"].as_array().into_iter().flatten().filter_map(|x| x.as_str().map(String::from)).collect();
    let mut woke = vec![];
    for m in v["mates"].as_array().into_iter().flatten() {
        let mut status = Status::parse(m["status"].as_str().unwrap_or(""));
        let doing = m["doing"].as_str().unwrap_or("").to_string();
        let name = m["name"].as_str().unwrap_or("").to_string();
        if status.live() {
            woke.push(format!("{name} ({})", if doing.is_empty() { status.name() } else { &doing }));
            status = Status::Paused;
        }
        let mut inbox: Vec<String> = m["inbox"].as_array().into_iter().flatten().filter_map(|x| x.as_str().map(String::from)).collect();
        // Preserve any steer messages that were in flight before restart/crash.
        for s in m["steer"].as_array().into_iter().flatten().filter_map(|x| x.as_str()) {
            inbox.push(s.to_string());
        }
        let passive: Vec<String> = m["passive"].as_array().into_iter().flatten().filter_map(|x| x.as_str().map(String::from)).collect();
        t.mates.push(Mate {
            name,
            model: m["model"].as_str().unwrap_or("").into(),
            status,
            doing,
            report: m["report"].as_str().unwrap_or("").into(),
            inbox,
            passive,
            steer: Arc::default(),
            cancel: Arc::default(),
            thread: false,
            thread_id: 0,
            turn_gen: 0,
            w: Watch::default(),
        });
    }
    for p in v["proposals"].as_array().into_iter().flatten() {
        let votes = p["votes"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|x| (x[0].as_str().unwrap_or("").to_string(), x[1] == true, x[2].as_str().unwrap_or("").to_string()))
            .collect();
        t.proposals.push(Proposal {
            id: p["id"].as_u64().unwrap_or(0) as usize,
            by: p["by"].as_str().unwrap_or("").into(),
            text: p["text"].as_str().unwrap_or("").into(),
            votes,
            tallied: p["tallied"] == true,
            open: p["open"] == true,
        });
    }
    if !woke.is_empty() {
        t.notice = Some(format!("[atom: agents from before the restart, now paused: {}; resume them with agent resume]", woke.join(", ")));
    }
}

/// On exit: pause working agents and wait (bounded ~2s) for teammate threads
/// to finish saving their conversations cleanly before exiting.
pub fn shutdown() {
    let mut t = team();
    t.shutting_down = true;
    for m in &mut t.mates {
        if m.status.live() {
            m.status = Status::Paused;
            m.w.redirect = false;
            m.turn_gen = m.turn_gen.wrapping_add(1);
            m.cancel.store(true, Relaxed);
        }
    }
    save_meta(&t);
    CHANGED.notify_all();
    let deadline = Instant::now() + Duration::from_secs(2);
    while t.mates.iter().any(|m| m.thread) {
        let Some(rem) = deadline.checked_duration_since(Instant::now()) else { break };
        if rem.is_zero() {
            break;
        }
        t = CHANGED.wait_timeout(t, rem.min(Duration::from_millis(50))).unwrap_or_else(|e| e.into_inner()).0;
    }
    t.shutting_down = false;
    save_meta(&t);
    drop(t);
    flush_meta();
}

/// The team's state (not the conversations: each agent saves its own).
fn save_meta(t: &Team) {
    let Some(dir) = &t.dir else { return };
    let mates: Vec<Value> = t
        .mates
        .iter()
        .map(|m| {
            let steer: Vec<String> = m.steer.lock().unwrap_or_else(|e| e.into_inner()).clone();
            json!({
                "name": m.name,
                "model": m.model,
                "status": m.status.name(),
                "doing": m.doing,
                "report": m.report,
                "inbox": m.inbox,
                "steer": steer,
                "passive": m.passive,
            })
        })
        .collect();
    let proposals: Vec<Value> = t
        .proposals
        .iter()
        .map(|p| json!({"id": p.id, "by": p.by, "text": p.text, "votes": p.votes.iter().map(|v| json!([v.0, v.1, v.2])).collect::<Vec<_>>(), "tallied": p.tallied, "open": p.open}))
        .collect();
    let d = dir.join("agents");
    let data = json!({"mates": mates, "proposals": proposals, "main": t.main}).to_string();
    // Callers hold the team lock, which the UI also takes every frame: the
    // synced write (slow on NTFS) happens on a writer thread, in order.
    static W: std::sync::OnceLock<Mutex<std::sync::mpsc::Sender<(PathBuf, String)>>> = std::sync::OnceLock::new();
    let tx = W.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::channel::<(PathBuf, String)>();
        std::thread::spawn(move || {
            for (d, data) in rx {
                let _ = fs::create_dir_all(&d);
                let _ = write_atomic(&d.join("team.json"), data.as_bytes());
                META_PENDING.fetch_sub(1, Relaxed);
            }
        });
        Mutex::new(tx)
    });
    META_PENDING.fetch_add(1, Relaxed);
    if tx.lock().unwrap_or_else(|e| e.into_inner()).send((d, data)).is_err() {
        META_PENDING.fetch_sub(1, Relaxed);
    }
}

static META_PENDING: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Wait (briefly) until queued team.json writes are on disk.
fn flush_meta() {
    let t0 = Instant::now();
    while META_PENDING.load(Relaxed) > 0 && t0.elapsed() < Duration::from_secs(3) {
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// An agent's conversation, saved after each step (including MCP generation & context tokens).
pub fn save_conversation(path: &Path, system: &str, tools: &Value, msgs: &[Value], mcp: Option<u64>, ctx: u64) {
    if let Some(d) = path.parent() {
        let _ = fs::create_dir_all(d);
    }
    let _ = write_atomic(path, json!({"system": system, "tools": tools, "msgs": msgs, "mcp": mcp, "ctx": ctx}).to_string().as_bytes());
}
