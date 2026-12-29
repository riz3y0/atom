//! Swarms: one leader (the main agent) splits a big job into a graph of tasks, and up to
//! hundreds of short-lived workers carry it out. The leader only plans and judges; what
//! runs when is decided here, without spending tokens on it:
//!
//! - a task starts once everything it needs is done, longest remaining chain first
//! - tasks that name the same files never run at the same time
//! - the first worker goes alone until its first reply, so the others find their shared
//!   prompt in the provider's cache; from there on every reply makes room for one more
//!   worker, and a rate limit halves the room
//! - a broken-off task is tried once more; one that fails takes only its dependents along,
//!   and five errors in a row stop the launch of more
//! - reports go to files: dependents and the leader get excerpts that fit a fixed budget
//!
//! After `/swarm TEXT` the leader first offers numbers of agents; what the user picks is the
//! most that ever work at once.
//!
//! Off until `/swarm` or `"swarm": true` in config.json.
use crate::agent::{self, Ev, Stats};
use crate::config::Config;
use crate::team::Spawn;
use crate::tools::Question;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

const MAX_TASKS: usize = 1000;
/// Workers at once, unless the leader says otherwise, and at most.
const PARALLEL: usize = 100;
const MAX_PARALLEL: usize = 256;
/// Workers at once before the provider has shown that it takes more.
const FIRST_ROOM: usize = 8;
/// Characters of other tasks' reports in a worker's prompt, and in the leader's result.
const NEEDS_CHARS: usize = 24_000;
const RESULT_CHARS: usize = 16_000;
const ERRORS_IN_A_ROW: usize = 5;

const WORKER: &str = "You are one worker of a swarm: a leader split a big job into tasks, and others do the rest at the same time. Do exactly your task. Change only files your task is about; others may be editing the rest right now, so leave unfamiliar changes alone and don't run repo-wide builds, formatters or git commands unless your task says so. Start your report with one sentence that says the outcome, then only what the next step needs: findings with path:line, names, numbers, what is left open. If the task can't be done, start with `FAILED:` and the reason.";

static ENABLED: AtomicBool = AtomicBool::new(false);

pub fn enable(on: bool) {
    ENABLED.store(on, Relaxed);
}

pub fn enabled() -> bool {
    ENABLED.load(Relaxed)
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum State {
    Waiting,
    Running,
    Done,
    Failed,
    /// Something it needs failed.
    Blocked,
    Stopped,
}

/// A task or a whole group of them that has to be settled first.
#[derive(Clone)]
struct Need {
    name: String,
    members: Vec<usize>,
}

#[derive(Clone)]
struct Task {
    id: String,
    /// The task it was expanded from (`items`), else its own id.
    group: String,
    prompt: String,
    needs: Vec<Need>,
    files: Vec<String>,
    brief: Arc<str>,
    cfg: Config,
    crew: Arc<Spawn>,
    state: State,
    tries: usize,
    /// Tells a worker that was stopped or replaced from the current one.
    run: u64,
    cancel: Arc<AtomicBool>,
    started: Instant,
    doing: String,
    /// The report, or why there is none.
    report: String,
    file: Option<PathBuf>,
    /// The leader knows how it ended.
    told: bool,
    /// Tasks in the longest chain that waits for this one, and how many wait directly.
    rank: usize,
    wanted: usize,
}

#[derive(Clone, Copy, PartialEq)]
enum Cache {
    Cold,
    Warming,
    Warm,
}

/// How many agents the user agreed to.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Plan {
    /// Never asked: the leader's own number counts.
    Open,
    /// Nothing runs before the user has chosen.
    Due,
    Chosen(usize),
}

struct Board {
    plan: Plan,
    /// Counts what makes an open question obsolete: a new `/swarm TEXT`, a cleared session.
    era: u64,
    tasks: Vec<Task>,
    runs: u64,
    room: usize,
    max: usize,
    shrunk: Option<Instant>,
    cache: Cache,
    errors: usize,
    halted: Option<String>,
    used: Stats,
    /// For the leader's next turn, without waking it.
    aside: Option<String>,
}

static BOARD: Mutex<Board> = Mutex::new(Board::new());
static CHANGED: Condvar = Condvar::new();

fn board() -> MutexGuard<'static, Board> {
    BOARD.lock().unwrap_or_else(|e| e.into_inner())
}

pub fn def() -> Value {
    json!({
        "name": "swarm",
        "description": "Lead a swarm: hand over a graph of tasks and up to hundreds of workers do them in parallel. You are the only leader; workers can't start others. For big jobs that split into many independent parts (audit or migrate every module, research many sources, try many variants); for a few parts use `task`, and do small work yourself, because every worker costs tokens.\n`offer` first, when a user is there and hasn't given a number: look around just enough to size the job, then give 2-4 `choices`; the user picks one or types another, and that is the most that work at once. Recommend the number that finishes best and soonest: count the pieces that can really go on at the same time, not what is possible. Shared files, a slow build and merging the results limit it; often 1 (you, no swarm) or 2 is best, and hundreds only fit hundreds of independent parts.\nThen learn what a good split needs and make one `run` call with the whole graph.\n- Each task: its own piece, a result you can check, and nothing another task does too. Put facts that all need (goal, conventions, paths) in `brief` once: workers start from nothing and share it cheaply.\n- `items` makes one task into many: `{item}` in the prompt is replaced, ids become id-1, id-2, …; `needs: [\"id\"]` then waits for the whole group.\n- `needs` hands a task the reports of those it names. End wide fans in a task that merges them (a few layers of about 10-25 each for very wide ones), so you read one conclusion instead of a hundred.\n- `files`: paths a task edits; tasks that share one never overlap. Leave repo-wide builds and tests to a last task that needs all edits.\n- effort low and a cheaper model for lookups and mechanical edits; more only where judgement is needed.\nScheduling, rate limits, cache warm-up and one retry are automatic. The result is push-notified when the swarm is through: do NOT poll, go on or end your turn. Then judge it: check what matters yourself, and call `run` again to follow up (new tasks may need finished ones; an id that failed is replaced, and what it blocked goes on; no tasks: go on after a halt).\nstatus: one look at the board. stop: everything, or the task `id`.",
        "input_schema": {"type": "object", "properties": {
            "action": {"type": "string", "enum": ["offer", "run", "status", "stop"]},
            "split": {"type": "string", "description": "offer: one sentence for the user on how the job splits"},
            "choices": {"type": "array", "items": {"type": "object", "properties": {
                "agents": {"type": "integer"},
                "why": {"type": "string", "description": "a few words: who does what, or what more would run into"},
                "time": {"type": "string", "description": "rough time, only if you have a basis for it"},
                "recommended": {"type": "boolean", "description": "true for exactly one"},
            }, "required": ["agents", "why"]}},
            "brief": {"type": "string", "description": "what every worker must know"},
            "tasks": {"type": "array", "items": {"type": "object", "properties": {
                "id": {"type": "string"},
                "prompt": {"type": "string"},
                "items": {"type": "array", "items": {"type": "string"}},
                "needs": {"type": "array", "items": {"type": "string"}},
                "files": {"type": "array", "items": {"type": "string"}, "description": "paths it edits; {item} works here too"},
                "effort": {"type": "string", "description": "low, medium (most), high, xhigh, max"},
                "model": {"type": "string"},
            }, "required": ["id", "prompt"]}},
            "parallel": {"type": "integer", "description": "most workers at once; the user's number is the upper limit"},
            "id": {"type": "string"},
        }, "required": ["action"]},
    })
}

pub fn summary(i: &Value) -> String {
    let n = i["tasks"].as_array().map_or(0, |t| t.iter().map(|t| t["items"].as_array().map_or(1, Vec::len)).sum());
    match i["action"].as_str().unwrap_or("") {
        "run" => format!("run {n} task{}", if n == 1 { "" } else { "s" }),
        "offer" => {
            let n: Vec<String> = i["choices"].as_array().into_iter().flatten().filter_map(|c| c["agents"].as_u64()).map(|n| n.to_string()).collect();
            format!("offer {} agents", n.join(" / "))
        }
        a => format!("{a} {}", i["id"].as_str().unwrap_or("")).trim().to_string(),
    }
}

/// `/swarm TEXT`: the prompt for the leader, and a note for the user when TEXT has the number
/// of agents already. Without one the leader has to offer some before anything runs.
pub fn begin(text: &str) -> Result<(String, Option<String>), String> {
    let (n, goal) = number_in_command(text);
    if goal.is_empty() {
        return Err("say what the swarm should do: /swarm TEXT, or /swarm 20 TEXT for at most 20 agents".into());
    }
    let n = n.map(clamp);
    board().plan_for(n.as_ref().map(|c| c.0));
    let note = n.as_ref().map(|(n, clamped)| match n {
        1 => format!("1 agent: no swarm, the model does it itself{clamped}"),
        n => format!("swarm of at most {n} agents{clamped}"),
    });
    Ok((lead(goal, n.map(|c| c.0)), note))
}

fn lead(goal: &str, agents: Option<usize>) -> String {
    let how = match agents {
        Some(1) => return format!("{goal}\n\n[The user wants one agent on this: do it yourself, without a swarm.]"),
        Some(n) => format!("The user set the number: at most {n} agents at once, so don't `offer`. Look around just enough to split the work well"),
        None => "First look around just enough to see how the work splits, then `offer` the user numbers of agents, recommending the one that finishes best and soonest, even if that is 1 or 2. With their choice, split the work to fit it".into(),
    };
    format!("Lead a swarm on this: {goal}\n\nUse the `swarm` tool. {how}, run the whole graph in one call, then judge what comes back, follow up where it falls short, and check the outcome yourself before you report.")
}

/// The number within what a swarm can be, and a remark if that changed it.
fn clamp(n: usize) -> (usize, String) {
    let to = n.clamp(1, MAX_PARALLEL);
    (to, if to == n { String::new() } else { format!(" ({n} isn't possible: 1 to {MAX_PARALLEL})") })
}

/// A word that is a whole number, whatever punctuation is around it.
fn number(word: &str) -> Option<usize> {
    let w = word.trim_matches(|c: char| ".,;:!?()\"'~".contains(c)).replace(',', "");
    // Digits that don't fit are still a number, only far too large.
    (!w.is_empty() && w.bytes().all(|b| b.is_ascii_digit())).then(|| w.parse().unwrap_or(usize::MAX))
}

fn bare(word: &str) -> String {
    word.trim_matches(|c: char| !c.is_alphanumeric()).to_lowercase()
}

fn means_agents(word: &str) -> bool {
    matches!(bare(word).as_str(), "agent" | "agents" | "worker" | "workers" | "subagent" | "subagents")
}

/// The number of agents in `20 migrate …`, `20 agents: migrate …` or `migrate … with 20 agents`,
/// and the job, without a leading `20 agents`.
fn number_in_command(text: &str) -> (Option<usize>, &str) {
    let text = text.trim();
    let (first, rest) = text.split_once(char::is_whitespace).unwrap_or((text, ""));
    let rest = rest.trim_start();
    if let Some(n) = number(first) {
        let (second, after) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
        if means_agents(second) {
            return (Some(n), after.trim_start());
        }
        // A year, say, is no number of agents. A smaller one may still count something in the
        // job (`3 bugs to fix`), so the job keeps it.
        if (1..=1000).contains(&n) {
            return (Some(n), if rest.is_empty() { rest } else { text });
        }
    }
    let words: Vec<&str> = text.split_whitespace().collect();
    let said = words.windows(3).find_map(|w| number(w[1]).filter(|_| means_agents(w[2]) && matches!(bare(w[0]).as_str(), "with" | "use" | "using")));
    (said, text)
}

/// What `offer` puts to the user: the options with their numbers, the recommended one first.
fn choices(i: &Value) -> Result<Vec<(usize, String)>, String> {
    let list = i["choices"].as_array().map_or(&[][..], Vec::as_slice);
    if !(2..=4).contains(&list.len()) {
        return Err("offer 2 to 4 `choices`, each with `agents` and `why`".into());
    }
    if list.iter().filter(|c| c["recommended"] == true).count() != 1 {
        return Err("set `recommended` on exactly one choice".into());
    }
    let line = |v: &Value| cut(&v.as_str().unwrap_or("").split_whitespace().collect::<Vec<_>>().join(" "), 200);
    let mut out: Vec<(usize, String)> = vec![];
    for c in list {
        let n = c["agents"].as_u64().filter(|n| (1..=MAX_PARALLEL as u64).contains(n)).ok_or_else(|| format!("`agents` is a number from 1 to {MAX_PARALLEL}"))? as usize;
        if out.iter().any(|(o, _)| *o == n) {
            return Err(format!("{n} agents are offered twice"));
        }
        let (why, time) = (line(&c["why"]), line(&c["time"]));
        if why.is_empty() {
            return Err(format!("say `why` for {n} agents"));
        }
        let recommended = c["recommended"] == true;
        let mut s = format!("{}{}: {why}", agents(n), if recommended { " (recommended)" } else { "" });
        if !time.is_empty() {
            s += &format!(" · {time}");
        }
        out.insert(if recommended { 0 } else { out.len() }, (n, s));
    }
    Ok(out)
}

fn agents(n: usize) -> String {
    format!("{n} agent{}", if n == 1 { "" } else { "s" })
}

/// The number an answer means, if it surely means one: a picked option, `20`, `use 20 please`,
/// `20 agents, but leave the docs`. Anything else is for the leader to understand.
fn chosen(answer: &str, options: &[(usize, String)]) -> Option<usize> {
    let answer = answer.trim();
    if let Some((n, _)) = options.iter().find(|(_, o)| o == answer) {
        return Some(*n);
    }
    let words: Vec<&str> = answer.split_whitespace().collect();
    let filler = |w: &str| {
        ["", "use", "take", "go", "with", "just", "make", "it", "let's", "lets", "do", "try", "ok", "okay", "yes", "please", "i", "want", "thanks"].contains(&bare(w).as_str()) || means_agents(w)
    };
    let numbers: Vec<usize> = words.iter().filter_map(|w| number(w)).collect();
    match numbers[..] {
        [] if matches!(bare(answer).as_str(), "recommended" | "the recommended one" | "yes" | "ok" | "okay" | "default") => options.first().map(|o| o.0),
        [n] => {
            let named = words.windows(2).any(|w| number(w[0]).is_some() && means_agents(w[1]));
            let unsure = |w: &&str| ["not", "no", "don't", "dont", "than", "under", "over", "or", "why", "most", "least"].contains(&bare(w).as_str()) || w.contains('?');
            (words.iter().all(|w| number(w).is_some() || filler(w)) || named && !words.iter().any(|w| unsure(&w))).then_some(n)
        }
        _ => None,
    }
}

/// Lets the user choose how many agents work at once.
fn offer(i: &Value, crew: &Spawn, wait: bool, cancel: &AtomicBool) -> Result<String, String> {
    let options = choices(i)?;
    let era = {
        let mut b = board();
        b.plan = Plan::Due;
        b.era
    };
    let answer = crew.ctx.ask.as_ref().filter(|_| !wait).and_then(|ask| {
        let split = i["split"].as_str().unwrap_or("").split_whitespace().collect::<Vec<_>>().join(" ");
        let mut text = format!("How many agents should work on this? {}", cut(&split, 400)).trim_end().to_string();
        if !crew.auto.load(Relaxed) {
            text += "\nAuto-accept is off, so the agents of a swarm can only read, not change anything.";
        }
        ask(&Question { text, options: options.iter().map(|o| o.1.clone()).collect() })
    });
    if cancel.load(Relaxed) {
        return Err("interrupted before the user chose".into());
    }
    let mut b = board();
    if b.era != era {
        return Err("this offer is out of date: the user started something else".into());
    }
    b.answered(answer.as_deref(), &options, wait)
}

/// A `swarm` call. `crew` is None for anyone but the leader. With `wait` it returns when the
/// swarm is through: nobody would be there to hear about it later.
pub fn act(i: &Value, crew: Option<Spawn>, wait: bool, cancel: &AtomicBool) -> (bool, String) {
    let Some(crew) = crew else {
        return (false, "Only the main agent leads a swarm; do the task yourself.".into());
    };
    let r = match i["action"].as_str().unwrap_or("") {
        "offer" => offer(i, &crew, wait, cancel),
        "run" => run(i, crew).map(|started| {
            if !wait {
                return started + "\nYou'll get the result when the swarm is through; do NOT poll. Go on with other work or end your turn.";
            }
            let mut b = board();
            while !b.idle() && !cancel.load(Relaxed) {
                b = CHANGED.wait_timeout(b, Duration::from_millis(200)).unwrap_or_else(|e| e.into_inner()).0;
            }
            b.take_result().unwrap_or(started)
        }),
        "status" => Ok(status()),
        "stop" => stop(i["id"].as_str().unwrap_or("")).inspect(|_| {
            for t in board().tasks.iter_mut().filter(|t| t.state == State::Stopped) {
                t.told = true;
            }
        }),
        a => Err(format!("unknown action {a:?}: offer, run, status or stop")),
    };
    match r {
        Ok(s) => (true, s),
        Err(s) => (false, s),
    }
}

fn strings(v: &Value) -> Vec<String> {
    v.as_array().into_iter().flatten().filter_map(|s| s.as_str()).map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect()
}

fn run(i: &Value, crew: Spawn) -> Result<String, String> {
    let crew = Arc::new(crew);
    let brief: Arc<str> = i["brief"].as_str().unwrap_or("").trim().into();
    let list = i["tasks"].as_array().map_or(&[][..], Vec::as_slice);
    let mut b = board();
    let max = b.most(i["parallel"].as_u64())?;
    // Checked as a whole before anything changes.
    let mut tasks = b.tasks.clone();
    let mut added: Vec<(usize, Vec<String>)> = vec![];
    for t in list {
        let group = t["id"].as_str().unwrap_or("").trim().to_string();
        if group.is_empty() || group.len() > 60 || !group.chars().all(|c| c.is_alphanumeric() || "-_.".contains(c)) || group.starts_with('.') {
            return Err(format!("task id {group:?}: use a short name of letters, digits, - _ or ."));
        }
        let prompt = t["prompt"].as_str().unwrap_or("").trim();
        if prompt.is_empty() {
            return Err(format!("task {group} has no prompt"));
        }
        let mut cfg = crew.cfg.clone();
        if let Some(m) = t["model"].as_str().filter(|m| !m.is_empty()) {
            cfg = agent::resolve_model(m, &cfg, crew.home.as_ref(), &crew.providers, &crew.models).map_err(|e| format!("task {group}: {e}"))?;
        }
        agent::delegate_effort(&mut cfg, t["effort"].as_str().unwrap_or(""));
        let items = strings(&t["items"]);
        if t["items"].is_array() && items.is_empty() {
            return Err(format!("task {group} has an empty list of items"));
        }
        let each: Vec<(String, Option<&String>)> = match items.len() {
            0 => vec![(group.clone(), None)],
            _ => items.iter().enumerate().map(|(n, x)| (format!("{group}-{}", n + 1), Some(x))).collect(),
        };
        for (id, item) in each {
            let fill = |s: &str| item.map_or(s.to_string(), |x| s.replace("{item}", x));
            let mut prompt_ = fill(prompt);
            if let Some(x) = item.filter(|_| !prompt.contains("{item}")) {
                prompt_ += &format!("\n\nYour item: {x}");
            }
            let new = Task {
                id: id.clone(),
                group: group.clone(),
                prompt: prompt_,
                needs: vec![],
                files: strings(&t["files"]).iter().map(|f| fill(f).trim_start_matches("./").trim_end_matches('/').to_string()).collect(),
                brief: brief.clone(),
                cfg: cfg.clone(),
                crew: crew.clone(),
                state: State::Waiting,
                tries: 0,
                run: 0,
                cancel: Arc::default(),
                started: Instant::now(),
                doing: String::new(),
                report: String::new(),
                file: None,
                told: false,
                rank: 0,
                wanted: 0,
            };
            let at = match tasks.iter().position(|t| t.id == id) {
                Some(at) if added.iter().any(|(a, _)| *a == at) => return Err(format!("two tasks are called {id}")),
                Some(at) if matches!(tasks[at].state, State::Waiting | State::Running) => {
                    return Err(format!("task {id} is still on the board; stop it first or pick another id"));
                }
                Some(at) => {
                    tasks[at] = new;
                    at
                }
                None => {
                    tasks.push(new);
                    tasks.len() - 1
                }
            };
            added.push((at, strings(&t["needs"])));
        }
    }
    if tasks.len() > MAX_TASKS {
        return Err(format!("{} tasks are too many for one swarm (at most {MAX_TASKS}); make them bigger", tasks.len()));
    }
    if added.is_empty() && !tasks.iter().any(|t| t.state == State::Waiting) {
        return Err("no tasks to run: give `tasks`, each with an id and a prompt".into());
    }
    for (at, needs) in &added {
        let mut v = vec![];
        for name in needs {
            let members: Vec<usize> = (0..tasks.len()).filter(|&k| tasks[k].id == *name || tasks[k].group == *name).collect();
            if members.is_empty() {
                return Err(format!("task {} needs {name}, which doesn't exist", tasks[*at].id));
            }
            v.push(Need { name: name.clone(), members });
        }
        tasks[*at].needs = v;
    }
    // What a replaced task held up can go on.
    for t in tasks.iter_mut().filter(|t| t.state == State::Blocked) {
        (t.state, t.told) = (State::Waiting, false);
    }
    let layers = rank(&mut tasks)?;
    if b.idle() {
        // Whatever was cached for the last round may be gone by now.
        (b.cache, b.errors, b.room) = (Cache::Cold, 0, FIRST_ROOM);
    }
    b.tasks = tasks;
    b.halted = None;
    b.max = max;
    b.room = b.room.min(b.max);
    b.settle();
    b.launch();
    let waiting = b.count(State::Waiting) + b.count(State::Running);
    let mut s = format!("swarm at work: {waiting} task{} in {layers} layer{}, at most {} at once", if waiting == 1 { "" } else { "s" }, if layers == 1 { "" } else { "s" }, b.max);
    if !crew.auto.load(Relaxed) {
        s += "\nAuto-accept is off, so the workers can only use read-only tools.";
    }
    Ok(s)
}

/// Works out how much depends on every task; returns the number of layers. Fails on a cycle.
fn rank(tasks: &mut [Task]) -> Result<usize, String> {
    let n = tasks.len();
    let mut open = vec![0; n];
    let mut after: Vec<Vec<usize>> = vec![vec![]; n];
    for (k, t) in tasks.iter().enumerate() {
        for &m in t.needs.iter().flat_map(|d| &d.members) {
            open[k] += 1;
            after[m].push(k);
        }
    }
    let mut order: Vec<usize> = (0..n).filter(|&k| open[k] == 0).collect();
    let mut depth = vec![1; n];
    let mut at = 0;
    while at < order.len() {
        let k = order[at];
        at += 1;
        for &a in &after[k] {
            // Layers count what is still to do.
            let done = tasks[k].state == State::Done;
            depth[a] = depth[a].max(depth[k] + usize::from(!done));
            open[a] -= 1;
            if open[a] == 0 {
                order.push(a);
            }
        }
    }
    if order.len() < n {
        let stuck: Vec<&str> = (0..n).filter(|&k| open[k] > 0).map(|k| tasks[k].id.as_str()).take(8).collect();
        return Err(format!("these tasks wait for each other in a circle: {}", stuck.join(", ")));
    }
    for &k in order.iter().rev() {
        tasks[k].rank = after[k].iter().map(|&a| tasks[a].rank + 1).max().unwrap_or(0);
        tasks[k].wanted = after[k].len();
    }
    Ok((0..n).filter(|&k| tasks[k].state == State::Waiting).map(|k| depth[k]).max().unwrap_or(1))
}

/// Whether two tasks edit the same file, or one edits a folder the other's is in.
fn overlap(a: &[String], b: &[String]) -> bool {
    let within = |x: &str, y: &str| x == y || y.is_empty() || x.strip_prefix(y).is_some_and(|r| r.starts_with('/'));
    a.iter().any(|x| b.iter().any(|y| within(x, y) || within(y, x)))
}

fn cut(s: &str, max: usize) -> String {
    let s = s.trim();
    if s.len() <= max { s.to_string() } else { format!("{}…", &s[..s.floor_char_boundary(max)]) }
}

impl Board {
    const fn new() -> Self {
        Board {
            plan: Plan::Open,
            era: 0,
            tasks: Vec::new(),
            runs: 0,
            room: FIRST_ROOM,
            max: PARALLEL,
            shrunk: None,
            cache: Cache::Cold,
            errors: 0,
            halted: None,
            used: Stats { ctx: 0, limit: 0, hit: 0, fresh: 0, cache_write: 0, cached: 0, out: 0, reasoning: 0, cost: 0.0, saved_tokens: 0 },
            aside: None,
        }
    }

    /// A new job: the user's number, or none yet.
    fn plan_for(&mut self, agents: Option<usize>) {
        self.era += 1;
        self.plan = Plan::Due;
        if let Some(n) = agents {
            self.choose(n);
        }
    }

    fn choose(&mut self, n: usize) {
        self.plan = Plan::Chosen(n);
        // For what is at work already, too.
        self.max = self.max.min(n);
        self.room = self.room.min(self.max);
    }

    /// The most workers a run may have at once.
    fn most(&self, wanted: Option<u64>) -> Result<usize, String> {
        let wanted = wanted.map(|n| n.clamp(1, MAX_PARALLEL as u64) as usize);
        match self.plan {
            Plan::Open => Ok(wanted.unwrap_or(PARALLEL)),
            Plan::Due => Err("The user hasn't chosen how many agents may work on this: call `offer` first.".into()),
            Plan::Chosen(1) => Err("The user chose one agent: do the job yourself, without a swarm. `offer` again if it turns out to need more.".into()),
            Plan::Chosen(n) => Ok(wanted.map_or(n, |w| w.min(n))),
        }
    }

    /// Settles an offer with what the user answered, or with the recommended number.
    fn answered(&mut self, answer: Option<&str>, options: &[(usize, String)], nobody: bool) -> Result<String, String> {
        let answer = answer.map(str::trim).filter(|a| !a.is_empty());
        let (n, how) = match answer {
            Some(a) => {
                let Some(n) = chosen(a, options) else {
                    return Ok(format!("The user answered without settling on a number: {a}\nTake that into account and `offer` again; nothing can run before."));
                };
                let (n, clamped) = clamp(n);
                let words = if options.iter().any(|o| o.1 == a) { String::new() } else { format!(" In their words: {a}") };
                (n, format!("The user chose {}{clamped}.{words}", agents(n)))
            }
            None => {
                let n = options[0].0;
                let why = if nobody { "Nobody is there to ask" } else { "The user closed the question without choosing" };
                (n, format!("{why}, so your recommendation counts: {}. Say so in your report.", agents(n)))
            }
        };
        self.choose(n);
        Ok(match n {
            1 => format!("{how}\nDo the job yourself now, without a swarm."),
            n => format!("{how}\nAt most {n} work at once, follow-ups included. `run` the whole graph now."),
        })
    }

    fn count(&self, s: State) -> usize {
        self.tasks.iter().filter(|t| t.state == s).count()
    }

    fn idle(&self) -> bool {
        self.count(State::Running) == 0 && (self.halted.is_some() || self.count(State::Waiting) == 0)
    }

    /// Gives up on tasks whose needs failed. A group is good enough with half of it done.
    fn settle(&mut self) {
        loop {
            let lost: Vec<(usize, String)> = (0..self.tasks.len())
                .filter(|&k| self.tasks[k].state == State::Waiting)
                .filter_map(|k| {
                    let need = self.tasks[k].needs.iter().find(|n| {
                        let gone = n.members.iter().filter(|&&m| matches!(self.tasks[m].state, State::Failed | State::Blocked | State::Stopped)).count();
                        gone * 2 > n.members.len()
                    })?;
                    Some((k, format!("needs {}, which didn't succeed", need.name)))
                })
                .collect();
            if lost.is_empty() {
                return;
            }
            for (k, why) in lost {
                (self.tasks[k].state, self.tasks[k].report) = (State::Blocked, why);
            }
        }
    }

    /// The task to start next, if one can.
    fn next(&self) -> Option<usize> {
        let settled = |m: &usize| !matches!(self.tasks[*m].state, State::Waiting | State::Running);
        let busy: Vec<&Task> = self.tasks.iter().filter(|t| t.state == State::Running && !t.files.is_empty()).collect();
        (0..self.tasks.len())
            .filter(|&k| {
                let t = &self.tasks[k];
                t.state == State::Waiting && t.needs.iter().all(|n| n.members.iter().all(settled)) && !busy.iter().any(|o| overlap(&t.files, &o.files))
            })
            .min_by_key(|&k| (std::cmp::Reverse((self.tasks[k].rank, self.tasks[k].wanted)), k))
    }

    fn launch(&mut self) {
        while self.halted.is_none() {
            let running = self.count(State::Running);
            let room = if self.cache == Cache::Warm { self.room } else { 1 };
            if running >= room {
                break;
            }
            let Some(k) = self.next() else { break };
            if self.cache == Cache::Cold {
                self.cache = Cache::Warming;
            }
            let prompt = self.prompt(k);
            self.runs += 1;
            let run = self.runs;
            let t = &mut self.tasks[k];
            (t.state, t.run, t.started, t.doing) = (State::Running, run, Instant::now(), "starting".into());
            t.tries += 1;
            t.cancel = Arc::default();
            let (crew, cfg, brief, cancel, id) = (t.crew.clone(), t.cfg.clone(), t.brief.clone(), t.cancel.clone(), t.id.clone());
            let started = thread::Builder::new().name("swarm".into()).spawn(move || work(k, run, &id, &prompt, &crew, cfg, &brief, cancel));
            if started.is_err() {
                // Out of threads: what is running makes room again.
                let t = &mut self.tasks[k];
                (t.state, t.tries) = (State::Waiting, t.tries - 1);
                self.max = running.max(1);
                if running == 0 {
                    self.halted = Some("this machine can't start more threads".into());
                }
                break;
            }
        }
        CHANGED.notify_all();
    }

    /// A task's prompt with the reports it builds on.
    fn prompt(&self, k: usize) -> String {
        let t = &self.tasks[k];
        let mut s = t.prompt.clone();
        let mut from: Vec<usize> = t.needs.iter().flat_map(|n| n.members.iter().copied()).collect();
        from.sort_unstable();
        from.dedup();
        if !from.is_empty() {
            let each = (NEEDS_CHARS / from.len()).clamp(120, 8_000);
            s += "\n\nReports from the tasks yours builds on:";
            for m in from {
                let o = &self.tasks[m];
                s += &match (&o.state, &o.file) {
                    (State::Done, Some(f)) if o.report.trim().len() > each => format!("\n\n## {}\n{}\n[full report: {}]", o.id, cut(&o.report, each), f.display()),
                    (State::Done, _) => format!("\n\n## {}\n{}", o.id, o.report.trim()),
                    _ => format!("\n\n## {}\n[no result: {}]", o.id, cut(&o.report, 200)),
                };
            }
        }
        if t.tries > 0 && !t.report.is_empty() {
            s += &format!("\n\n[An earlier attempt at this broke off: {}. Its edits may be there already: look before you redo them.]", cut(&t.report, 300));
        }
        s
    }

    /// The worker `run` on task `k`, if it is still the current one.
    fn current(&mut self, k: usize, run: u64) -> Option<&mut Task> {
        self.tasks.get_mut(k).filter(|t| t.run == run && t.state == State::Running)
    }

    /// A reply came in: the shared prompt is cached and the provider keeps up.
    fn flowing(&mut self) {
        if self.cache == Cache::Warm {
            self.room = (self.room + 1).min(self.max);
        }
        self.cache = Cache::Warm;
        self.launch();
    }

    fn throttled(&mut self) {
        // The workers of one moment hit the same limit: that counts once.
        if self.shrunk.is_none_or(|t| t.elapsed() > Duration::from_secs(3)) {
            self.shrunk = Some(Instant::now());
            self.room = (self.count(State::Running).min(self.room) / 2).max(1);
        }
    }

    fn usage(&self) -> String {
        let u = &self.used;
        let cost = if u.cost > 0.0 { format!(" · ${:.2}", u.cost) } else { String::new() };
        format!("{} in, {} cached, {} out tokens{cost}", u.fresh + u.cache_write, u.cached, u.out)
    }

    /// How the swarm ended, for the leader: what nothing built on in full, the rest by name.
    fn take_result(&mut self) -> Option<String> {
        if !self.idle() || !self.tasks.iter().any(|t| !t.told && t.state != State::Waiting) {
            return None;
        }
        let new: Vec<usize> = (0..self.tasks.len()).filter(|&k| !self.tasks[k].told && self.tasks[k].state != State::Waiting).collect();
        let of = |s: State| new.iter().copied().filter(|&k| self.tasks[k].state == s).collect::<Vec<_>>();
        let (done, failed, blocked, stopped) = (of(State::Done), of(State::Failed), of(State::Blocked), of(State::Stopped));
        // Used by a later task that worked out, so its conclusion covers this one.
        let mut used = vec![false; self.tasks.len()];
        for t in self.tasks.iter().filter(|t| t.state == State::Done) {
            t.needs.iter().flat_map(|n| &n.members).for_each(|&m| used[m] = true);
        }
        let mut s = format!("[swarm through: {} of {} tasks done", done.len(), new.len());
        for (v, what) in [(&failed, "failed"), (&blocked, "blocked"), (&stopped, "stopped")] {
            if !v.is_empty() {
                s += &format!(", {} {what}", v.len());
            }
        }
        s += &format!(" · {} for the whole swarm]", self.usage());
        if let Some(why) = &self.halted {
            let left = self.count(State::Waiting);
            s += &format!("\nHalted with {left} task{} not started: {why}. Fix the cause or tell the user; `run` without tasks goes on.", if left == 1 { "" } else { "s" });
        }
        if let Some(dir) = done.iter().find_map(|&k| self.tasks[k].file.as_ref()?.parent()) {
            s += &format!("\nFull reports: {}/<id>.md", dir.display());
        }
        let list = |v: &[usize]| {
            let names: Vec<&str> = v.iter().map(|&k| self.tasks[k].id.as_str()).collect();
            if names.len() > 60 { format!("{} and {} more", names[..60].join(", "), names.len() - 60) } else { names.join(", ") }
        };
        for (n, &k) in failed.iter().enumerate() {
            if n == 20 {
                s += &format!("\nAlso failed: {}", list(&failed[20..]));
                break;
            }
            s += &format!("\n✗ {}: {}", self.tasks[k].id, cut(&self.tasks[k].report, 240));
        }
        if !blocked.is_empty() {
            s += &format!("\nBlocked by those: {}", list(&blocked));
        }
        let (inner, last): (Vec<usize>, Vec<usize>) = done.into_iter().partition(|&k| used[k]);
        if !inner.is_empty() {
            s += &format!("\nWent into later tasks: {}", list(&inner));
        }
        let each = (RESULT_CHARS / last.len().max(1)).clamp(60, 6_000);
        for k in last {
            s += &format!("\n\n## {}\n{}", self.tasks[k].id, cut(&self.tasks[k].report, each));
        }
        for k in new {
            self.tasks[k].told = true;
        }
        Some(s)
    }
}

/// One worker, start to end.
fn work(k: usize, run: u64, id: &str, prompt: &str, crew: &Spawn, cfg: Config, brief: &str, cancel: Arc<AtomicBool>) {
    let heard = AtomicBool::new(false);
    let watch = |e: &Ev, steps: usize| match e {
        Ev::Status(s) if ["HTTP 429", "HTTP 529", "HTTP 503"].iter().any(|c| s.contains(c)) => board().throttled(),
        Ev::Tool { name, input, .. } => {
            let mut b = board();
            if let Some(t) = b.current(k, run) {
                t.doing = format!("{steps} steps · {name}({})", cut(&crate::tools::summary(name, input), 80));
                b.flowing();
            }
        }
        Ev::Thinking | Ev::TextStart | Ev::ToolGen(_) if !heard.swap(true, Relaxed) => {
            let mut b = board();
            if b.current(k, run).is_some() {
                b.flowing();
            }
        }
        _ => {}
    };
    let role = if brief.is_empty() { WORKER.to_string() } else { format!("{WORKER}\n\nFrom the leader, for every worker:\n{brief}") };
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        agent::run_sub(cfg, prompt, crew.ctx.clone(), cancel, crew.auto.clone(), None, crew.parent.clone(), &role, &watch)
    }));
    let (ok, report, used) = match r {
        Ok(r) => (r.ok, r.report, r.stats),
        Err(_) => (false, "the worker crashed".to_string(), Stats::default()),
    };
    let dir = crew.ctx.spill.join("swarm");
    let file = dir.join(format!("{id}.md"));
    let file = (ok && std::fs::create_dir_all(&dir).and_then(|()| std::fs::write(&file, &report)).is_ok()).then_some(file);
    let mut b = board();
    b.used.fresh += used.fresh;
    b.used.cache_write += used.cache_write;
    b.used.cached += used.cached;
    b.used.out += used.out;
    b.used.cost += used.cost;
    let Some(t) = b.current(k, run) else {
        return CHANGED.notify_all();
    };
    // It says itself that it can't be done: another try would find the same.
    let refused = ok && report.trim_start().trim_start_matches('*').starts_with("FAILED");
    (t.report, t.file) = (report, file);
    t.state = match ok {
        true if refused => State::Failed,
        true => State::Done,
        false if t.tries < 2 => State::Waiting,
        false => State::Failed,
    };
    let why = cut(&t.report, 240);
    b.errors = if ok { 0 } else { b.errors + 1 };
    if b.errors >= ERRORS_IN_A_ROW {
        b.halted = Some(format!("{ERRORS_IN_A_ROW} errors in a row, the last one: {why}"));
    }
    b.settle();
    b.cache = Cache::Warm;
    b.launch();
}

/// Stops one task or all of them; finished ones keep their results.
pub fn stop(id: &str) -> Result<String, String> {
    let mut b = board();
    let mut n = 0;
    for t in b.tasks.iter_mut().filter(|t| id.is_empty() || t.id == id || t.group == id) {
        if matches!(t.state, State::Waiting | State::Running) {
            t.cancel.store(true, Relaxed);
            (t.state, t.report) = (State::Stopped, "stopped".into());
            n += 1;
        }
    }
    if n == 0 {
        return Err(if id.is_empty() { "no swarm is at work".into() } else { format!("no task {id} is waiting or running") });
    }
    b.settle();
    b.launch();
    Ok(format!("stopped {n} task{}", if n == 1 { "" } else { "s" }))
}

/// The user stops the swarm: the leader hears about it with the next prompt, not right now.
pub fn stop_by_user() -> String {
    match stop("") {
        Ok(s) => {
            let mut b = board();
            let result = b.take_result().unwrap_or_default();
            b.aside = Some(format!("[the user stopped the swarm]\n{result}"));
            s
        }
        Err(e) => e,
    }
}

/// Ends everything and forgets it (exit, /clear, another session).
pub fn clear() {
    let mut b = board();
    for t in &b.tasks {
        t.cancel.store(true, Relaxed);
    }
    let (runs, era) = (b.runs, b.era + 1);
    *b = Board { runs, era, ..Board::new() };
    CHANGED.notify_all();
}

pub fn status() -> String {
    let b = board();
    if b.tasks.is_empty() {
        return "no swarm yet".into();
    }
    let mut s = format!("swarm: {} of {} tasks done", b.count(State::Done), b.tasks.len());
    for (st, what) in [(State::Running, "at work"), (State::Waiting, "waiting"), (State::Failed, "failed"), (State::Blocked, "blocked"), (State::Stopped, "stopped")] {
        let n = b.count(st);
        if n > 0 {
            s += &format!(" · {n} {what}");
        }
    }
    s += &format!(" · {}", b.usage());
    if let Some(why) = &b.halted {
        s += &format!("\nhalted: {why}");
    }
    let mut by: HashMap<bool, usize> = HashMap::new();
    for t in b.tasks.iter().filter(|t| matches!(t.state, State::Running | State::Failed)) {
        let running = t.state == State::Running;
        let n = by.entry(running).or_default();
        *n += 1;
        if *n <= 20 {
            s += &match running {
                true => format!("\n● {} {}s · {}", t.id, t.started.elapsed().as_secs(), t.doing),
                false => format!("\n✗ {}: {}", t.id, cut(&t.report, 160)),
            };
        }
    }
    s
}

/// Done, all and running tasks of a swarm at work, for the UI.
pub fn progress() -> Option<(usize, usize, usize)> {
    let b = board();
    (!b.idle()).then(|| (b.count(State::Done), b.tasks.len(), b.count(State::Running)))
}

/// Workers at work.
pub fn running() -> usize {
    board().count(State::Running)
}

/// The swarm is through and the leader hasn't heard.
pub fn news() -> bool {
    let b = board();
    b.idle() && b.tasks.iter().any(|t| !t.told && t.state != State::Waiting)
}

pub fn take_news() -> Vec<String> {
    let mut b = board();
    b.aside.take().into_iter().chain(b.take_result()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn crew() -> Arc<Spawn> {
        let cfg = agent::test_config();
        Arc::new(Spawn { cfg, ctx: crate::tools::Ctx::new(std::env::temp_dir()), auto: Arc::default(), providers: vec![], fork: None, parent: None, home: None, models: vec![] })
    }

    fn task(crew: &Arc<Spawn>, id: &str, needs: &[usize], files: &[&str]) -> Task {
        Task {
            id: id.into(),
            group: id.into(),
            prompt: "p".into(),
            needs: needs.iter().map(|&m| Need { name: m.to_string(), members: vec![m] }).collect(),
            files: files.iter().map(|f| f.to_string()).collect(),
            brief: "".into(),
            cfg: crew.cfg.clone(),
            crew: crew.clone(),
            state: State::Waiting,
            tries: 0,
            run: 0,
            cancel: Arc::default(),
            started: Instant::now(),
            doing: String::new(),
            report: String::new(),
            file: None,
            told: false,
            rank: 0,
            wanted: 0,
        }
    }

    #[test]
    fn what_holds_up_the_most_goes_first_and_shared_files_wait() {
        let c = crew();
        let mut b = Board::new();
        b.tasks = vec![
            task(&c, "alone", &[], &[]),
            task(&c, "edit-dir", &[], &["src/ui"]),
            task(&c, "root", &[], &["src/ui/a.rs"]),
            task(&c, "mid", &[2], &[]),
            task(&c, "end", &[3], &[]),
        ];
        assert_eq!(rank(&mut b.tasks), Ok(3));
        assert_eq!(b.next(), Some(2), "the start of the longest chain");
        b.tasks[2].state = State::Running;
        assert_eq!(b.next(), Some(0), "edit-dir would touch the file root is editing");
        b.tasks[0].state = State::Done;
        assert_eq!(b.next(), None);
        b.tasks[2].state = State::Done;
        assert_eq!(b.next(), Some(3));

        b.tasks[2].needs = vec![Need { name: "end".into(), members: vec![4] }];
        assert!(rank(&mut b.tasks).unwrap_err().contains("circle"));
    }

    #[test]
    fn a_failure_takes_only_its_dependents_along() {
        let c = crew();
        let mut b = Board::new();
        b.tasks = (0..4).map(|n| task(&c, &format!("part-{n}"), &[], &[])).collect();
        b.tasks.push(task(&c, "after-0", &[0], &[]));
        b.tasks.push(task(&c, "after-that", &[4], &[]));
        let mut all = task(&c, "merge", &[], &[]);
        all.needs = vec![Need { name: "part".into(), members: vec![0, 1, 2, 3] }];
        b.tasks.push(all);
        rank(&mut b.tasks).unwrap();
        (b.tasks[0].state, b.tasks[0].report) = (State::Failed, "no such file".into());
        for k in 1..4 {
            (b.tasks[k].state, b.tasks[k].report) = (State::Done, format!("found {k}"));
        }
        b.settle();
        assert_eq!((b.tasks[4].state, b.tasks[5].state), (State::Blocked, State::Blocked));
        assert_eq!(b.next(), Some(6), "three of four parts are enough to merge");
        let p = b.prompt(6);
        assert!(p.contains("found 3") && p.contains("[no result: no such file]"), "{p}");

        assert!(b.take_result().is_none(), "merge is still to come");
        (b.tasks[6].state, b.tasks[6].report) = (State::Done, "all merged".into());
        let r = b.take_result().unwrap();
        assert!(r.contains("4 of 7 tasks done, 1 failed, 2 blocked"), "{r}");
        assert!(r.contains("✗ part-0: no such file") && r.contains("all merged"), "{r}");
        assert!(!r.contains("found 3"), "covered by the merge: {r}");
        assert!(b.take_result().is_none(), "told once");
    }

    #[test]
    fn the_crowd_grows_with_replies_and_halves_on_a_limit() {
        let mut b = Board::new();
        b.flowing();
        assert_eq!((b.room, b.cache == Cache::Warm), (FIRST_ROOM, true));
        for _ in 0..200 {
            b.flowing();
        }
        assert_eq!(b.room, PARALLEL);
        let c = crew();
        b.tasks = (0..60).map(|n| Task { state: State::Running, ..task(&c, &n.to_string(), &[], &[]) }).collect();
        b.throttled();
        b.throttled();
        assert_eq!(b.room, 30, "one moment counts once");
    }

    fn offered() -> Vec<(usize, String)> {
        let i = json!({"choices": [
            {"agents": 6, "why": "one per folder"},
            {"agents": 20, "why": "one per\nmodule", "time": "about 10 min", "recommended": true},
            {"agents": 1, "why": "no merging"},
        ]});
        choices(&i).unwrap()
    }

    #[test]
    fn an_offer_puts_the_recommended_number_first() {
        let texts: Vec<String> = offered().into_iter().map(|o| o.1).collect();
        assert_eq!(texts, ["20 agents (recommended): one per module · about 10 min", "6 agents: one per folder", "1 agent: no merging"]);
        let c = |n: u64, rec: bool| json!({"agents": n, "why": "w", "recommended": rec});
        for bad in [json!([c(2, true)]), json!([c(2, true), c(3, true)]), json!([c(2, false), c(3, false)]), json!([c(2, true), c(2, false)]), json!([c(0, true), c(2, false)]), json!([c(257, true), c(2, false)])] {
            assert!(choices(&json!({"choices": bad})).is_err(), "{bad}");
        }
    }

    #[test]
    fn only_a_clear_answer_is_a_number() {
        let o = offered();
        for (answer, n) in [
            (o[0].1.as_str(), Some(20)), (o[1].1.as_str(), Some(6)), (o[2].1.as_str(), Some(1)),
            ("20", Some(20)), (" 20 agents ", Some(20)), ("use 20 please", Some(20)), ("Let's go with 12.", Some(12)), ("1,000", Some(1000)),
            ("30 agents, but leave the docs alone", Some(30)), ("recommended", Some(20)), ("99999999999999999999999", Some(usize::MAX)),
            ("split it by file", None), ("option 2", None), ("20 minutes at most", None), ("not 20 agents", None), ("why 20 agents?", None),
            ("10 or 20", None), ("fewer than 20 agents", None), ("20-30", None),
        ] {
            assert_eq!(chosen(answer, &o), n, "{answer:?}");
        }
    }

    #[test]
    fn nothing_runs_before_the_choice_and_never_more_than_it() {
        let o = offered();
        let mut b = Board::new();
        assert_eq!((b.most(None), b.most(Some(300))), (Ok(PARALLEL), Ok(MAX_PARALLEL)), "a swarm of the model's own");
        b.plan_for(None);
        assert!(b.most(Some(2)).unwrap_err().contains("offer"));
        assert!(b.answered(Some("split it by file"), &o, false).unwrap().contains("split it by file"));
        assert_eq!(b.plan, Plan::Due, "words settle nothing");

        assert!(b.answered(Some("use 12"), &o, false).unwrap().contains("chose 12 agents"));
        assert_eq!((b.most(None), b.most(Some(200)), b.most(Some(3))), (Ok(12), Ok(12), Ok(3)));
        for _ in 0..200 {
            b.flowing();
        }
        assert_eq!(b.room, 12);

        b.plan_for(None);
        assert!(b.most(None).is_err(), "a new job, a new choice");
        let r = b.answered(Some("5000"), &o, false).unwrap();
        assert!(r.contains("5000 isn't possible") && b.plan == Plan::Chosen(MAX_PARALLEL), "{r}");

        b.plan_for(None);
        assert!(b.answered(None, &o, false).unwrap().contains("closed the question"));
        assert_eq!(b.plan, Plan::Chosen(20));
        assert!(b.answered(None, &o, true).unwrap().contains("Nobody is there"));

        assert!(b.answered(Some(&o[2].1), &o, false).unwrap().contains("yourself"));
        assert!(b.most(None).unwrap_err().contains("yourself"));
    }

    #[test]
    fn a_number_in_the_command_is_taken() {
        for (text, n, goal) in [
            ("20 migrate the tests", Some(20), "20 migrate the tests"),
            ("3 bugs to fix", Some(3), "3 bugs to fix"),
            ("20 agents: migrate", Some(20), "migrate"),
            ("5000 agents migrate", Some(5000), "migrate"),
            ("migrate it with 20 agents", Some(20), "migrate it with 20 agents"),
            ("migrate all 20 modules", None, "migrate all 20 modules"),
            ("make the pool take 20 workers", None, "make the pool take 20 workers"),
            ("2026 roadmap research", None, "2026 roadmap research"),
            ("20", Some(20), ""),
        ] {
            assert_eq!(number_in_command(text), (n, goal), "{text}");
        }
        assert_eq!((clamp(5000).0, clamp(0).0, clamp(7)), (MAX_PARALLEL, 1, (7, String::new())));
        assert!(lead("x", None).contains("`offer`") && lead("x", Some(9)).contains("at most 9") && lead("x", Some(1)).contains("yourself"));
    }

    #[test]
    fn an_interrupted_or_outdated_question_settles_nothing() {
        let i = json!({"action": "offer", "choices": [{"agents": 9, "why": "w", "recommended": true}, {"agents": 3, "why": "w"}]});
        let cancel = Arc::new(AtomicBool::new(false));
        let asked = Arc::new(Mutex::new(None));
        let mut crew = Arc::into_inner(crew()).unwrap();
        let (c, q) = (cancel.clone(), asked.clone());
        crew.ctx.ask = Some(Arc::new(move |question: &Question| {
            *q.lock().unwrap() = Some(question.clone());
            c.store(true, Relaxed);
            None
        }));
        assert!(offer(&i, &crew, false, &cancel).unwrap_err().contains("interrupted"));
        let q = asked.lock().unwrap().clone().unwrap();
        assert!(q.text.contains("Auto-accept is off") && q.options[0].starts_with("9 agents (recommended)"), "{q:?}");

        cancel.store(false, Relaxed);
        crew.ctx.ask = Some(Arc::new(|_: &Question| {
            clear();
            Some("9".into())
        }));
        assert!(offer(&i, &crew, false, &cancel).unwrap_err().contains("out of date"));
        assert!(!act(&i, None, false, &cancel).0, "only the leader offers");
        clear();
    }
}
