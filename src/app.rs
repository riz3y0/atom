//! The app protocol: what the Atom desktop and phone apps talk to.
//!
//! `atom serve` answers `/app/*` requests from paired devices (signed like the
//! peer tool's calls; see cluster.rs). Each open project runs in its own
//! worker process (`atom __app_worker`, started in that folder) that speaks
//! JSON lines on stdin/stdout: commands in, agent events out. The server
//! numbers the events and keeps them, so a client long-polls
//! `/app/events {sid, after}` and any number of devices can follow, or pick
//! up, the same session.
use crate::Res;
use crate::agent::{Agent, Ev, Past};
use crate::config;
use serde_json::{Value, json};
use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::time::{Duration, Instant};
use std::{fs, thread};

/// Events kept per session; older ones are dropped and a client that fell
/// that far behind gets a fresh history instead.
const KEEP: usize = 100_000;
/// Longest a long-poll waits for news.
const MAX_WAIT: Duration = Duration::from_secs(25);
/// Tool output sent to apps (the full text stays in the session).
const OUT_CAP: usize = 16 << 10;
/// Each string of an edit's input sent to apps, for its diff.
const INPUT_CAP: usize = 16 << 10;

// ---- the worker: one agent, JSON lines ----

enum Pending {
    Ask(mpsc::Sender<char>),
    Input(mpsc::Sender<Option<String>>),
    Present(mpsc::Sender<Res<()>>),
}

fn cap(s: &str, n: usize) -> String {
    if s.len() <= n {
        return s.to_string();
    }
    let mut cut = n;
    while !s.is_char_boundary(cut) {
        cut -= 1;
    }
    format!("{}\n[… {} KB more]", &s[..cut], (s.len() - cut) >> 10)
}

/// What an app needs of an edit-like call to draw its diff; Null for other
/// tools. The shapes, read by apps/atom-app/src/diff.rs:
///   write: {path, content}
///   edit:  {path, old_string?, new_string?, edits?: [{old_string, new_string}]}
///   patch: {diff}
fn slim_input(name: &str, input: &Value) -> Value {
    let keys: &[&str] = match name {
        "write" => &["path", "content"],
        "edit" => &["path", "old_string", "new_string"],
        "patch" => &["diff"],
        _ => return Value::Null,
    };
    let text = |v: &Value| v.as_str().map(|s| Value::from(cap(s, INPUT_CAP)));
    let mut o = serde_json::Map::new();
    for k in keys {
        if let Some(v) = text(&input[*k]) {
            o.insert((*k).into(), v);
        }
    }
    if let Some(edits) = input["edits"].as_array().filter(|_| name == "edit") {
        let edits: Vec<Value> = edits
            .iter()
            .take(50)
            .map(|e| json!({"old_string": text(&e["old_string"]), "new_string": text(&e["new_string"])}))
            .collect();
        o.insert("edits".into(), edits.into());
    }
    Value::Object(o)
}

/// A tool event for apps: id, name, summary, and the edit's input when it has one.
fn tool_json(ev: &str, id: String, name: &str, input: &Value) -> Value {
    let mut v = json!({"ev": ev, "id": id, "summary": crate::tools::summary(name, input), "name": name});
    let slim = slim_input(name, input);
    if !slim.is_null() {
        v["input"] = slim;
    }
    v
}

fn history_json(h: Vec<Past>) -> Value {
    Value::Array(
        h.into_iter()
            .map(|p| match p {
                Past::Said(role, t) => json!({"role": role, "text": t}),
                Past::Call { id, name, input, result, .. } => {
                    let mut v = tool_json("", id, &name, &input);
                    let o = v.as_object_mut().expect("an object");
                    o.remove("ev");
                    o.insert("role".into(), "tool".into());
                    o.insert("ok".into(), json!(result.as_ref().map(|r| r.0)));
                    o.insert("out".into(), json!(result.map(|r| cap(&r.1, OUT_CAP))));
                    v
                }
            })
            .collect(),
    )
}

/// `atom __app_worker`: run in the project folder by the server. Settings come
/// from the environment: ATOM_APP_RESUME ("last" or a session id), ATOM_APP_AUTO.
pub fn worker() -> Res<()> {
    let mut cfg = config::try_load()?.ok_or("this computer isn't signed in to a model provider yet: run `atom login` on it")?;
    let resume = std::env::var("ATOM_APP_RESUME").unwrap_or_default();
    if !resume.is_empty() && resume != "last" {
        if !cfg.raw.is_object() {
            cfg.raw = json!({});
        }
        cfg.raw["_resume_id"] = resume.clone().into();
    }
    crate::mods::start(&mut cfg, false);
    crate::lsp::set_enabled(cfg.lsp_enabled());
    let auto = Arc::new(AtomicBool::new(std::env::var("ATOM_APP_AUTO").is_ok_and(|v| v == "1")));
    let cancel = Arc::new(AtomicBool::new(false));
    let provs = crate::providers::all(&cfg);
    let mut a = Agent::new(cfg.clone(), resume == "last", auto.clone(), cancel.clone())?;
    a.set_providers(provs);

    let out = Arc::new(Mutex::new(std::io::stdout()));
    let send = {
        let out = out.clone();
        move |v: Value| {
            let mut o = out.lock().unwrap_or_else(|e| e.into_inner());
            let _ = writeln!(o, "{v}");
            let _ = o.flush();
        }
    };
    let pending: Arc<Mutex<HashMap<u64, Pending>>> = Arc::default();
    let next_ask = Arc::new(AtomicU64::new(1));
    let (tx, rx) = mpsc::channel::<Value>();

    // Commands that must act while a turn runs are handled on this thread.
    {
        let (pending, cancel, auto, send) = (pending.clone(), cancel.clone(), auto.clone(), send.clone());
        thread::spawn(move || {
            for line in std::io::stdin().lock().lines() {
                let Ok(line) = line else { break };
                let Ok(c) = serde_json::from_str::<Value>(&line) else { continue };
                match c["op"].as_str().unwrap_or("") {
                    "cancel" => {
                        cancel.store(true, Relaxed);
                        // Anything waiting on the user is answered "no".
                        for (_, p) in pending.lock().unwrap().drain() {
                            match p {
                                Pending::Ask(t) => drop(t.send('n')),
                                Pending::Input(t) => drop(t.send(None)),
                                Pending::Present(t) => drop(t.send(Ok(()))),
                            }
                        }
                    }
                    "answer" => {
                        let id = c["ask"].as_u64().unwrap_or(0);
                        let Some(p) = pending.lock().unwrap().remove(&id) else { continue };
                        match p {
                            Pending::Ask(t) => {
                                let v = c["value"].as_str().and_then(|s| s.chars().next()).filter(|c| matches!(c, 'y' | 'a' | 'n')).unwrap_or('n');
                                if v == 'a' {
                                    auto.store(true, Relaxed);
                                }
                                let _ = t.send(v);
                            }
                            Pending::Input(t) => drop(t.send(c["value"].as_str().map(String::from))),
                            Pending::Present(t) => drop(t.send(Ok(()))),
                        }
                        send(json!({"ev": "answered", "ask": id}));
                    }
                    "auto" => {
                        auto.store(c["on"].as_bool().unwrap_or(false), Relaxed);
                        send(json!({"ev": "auto", "on": auto.load(Relaxed)}));
                    }
                    _ => {
                        if tx.send(c).is_err() {
                            break;
                        }
                    }
                }
            }
            // The server went away: so does this session (jobs included).
            crate::tools::kill_jobs();
            crate::mcp::stop();
            crate::lsp::stop_all();
            std::process::exit(0);
        });
    }

    let mut emit = {
        let (pending, next_ask, send) = (pending.clone(), next_ask.clone(), send.clone());
        move |e: Ev| {
            let v = match e {
                Ev::TextStart => json!({"ev": "text_start"}),
                Ev::Text(t) => json!({"ev": "text", "t": t}),
                Ev::Thinking => json!({"ev": "thinking"}),
                Ev::Reasoning(t) => json!({"ev": "reasoning", "t": t}),
                Ev::Waiting => json!({"ev": "status", "t": "waiting"}),
                Ev::Status(t) => json!({"ev": "status", "t": if t.is_empty() { "waiting" } else { &t }}),
                Ev::ToolGen(name) => json!({"ev": "status", "t": format!("writing {name}")}),
                Ev::Tool { id, name, input, .. } => tool_json("tool", id, &name, &input),
                Ev::Call { id, name, input, state, .. } => {
                    let mut v = tool_json("call", id, &name, &input);
                    v["state"] = format!("{state:?}").into();
                    v
                }
                Ev::ToolTail { id, text } => json!({"ev": "tail", "id": id, "t": cap(&text, 4096)}),
                Ev::ToolOut { id, ok, out } => json!({"ev": "tool_out", "id": id, "ok": ok, "out": cap(&out, OUT_CAP)}),
                Ev::Ask(req, t) => {
                    let id = next_ask.fetch_add(1, Relaxed);
                    pending.lock().unwrap().insert(id, Pending::Ask(t));
                    json!({"ev": "ask", "ask": id, "summary": req.summary, "preview": req.preview.map(|p| cap(&p, OUT_CAP)), "danger": req.danger})
                }
                Ev::Input { prompt, options, tx } => {
                    let id = next_ask.fetch_add(1, Relaxed);
                    pending.lock().unwrap().insert(id, Pending::Input(tx));
                    json!({"ev": "input", "ask": id, "prompt": prompt, "options": options})
                }
                Ev::Present(view, reply) => {
                    // Apps show Markdown; every other view is a terminal panel.
                    if let crate::agent::Presentation::Markdown(md) = view {
                        let id = next_ask.fetch_add(1, Relaxed);
                        pending.lock().unwrap().insert(id, Pending::Present(reply));
                        json!({"ev": "present", "ask": id, "markdown": md})
                    } else {
                        let _ = reply.send(Ok(()));
                        return;
                    }
                }
                Ev::Inspect(_) | Ev::Checkpoints(_) | Ev::Verified(_) | Ev::Providers(_) | Ev::Args(_) => return,
                Ev::Stats(s) => json!({"ev": "stats", "ctx": s.ctx, "limit": s.limit, "cost": s.cost, "out": s.out, "hit": s.hit}),
                Ev::Todos(t) => json!({"ev": "todos", "items": t.into_iter().map(|(x, s)| json!({"state": s, "text": x})).collect::<Vec<_>>()}),
                Ev::Info(t) => json!({"ev": "info", "t": t}),
                Ev::Error(t) => json!({"ev": "error", "t": t}),
                Ev::Models(list) => json!({"ev": "models", "list": list.into_iter().map(|m| m.id).collect::<Vec<_>>()}),
                Ev::State(s) => json!({"ev": "state", "model": s.model, "effort": s.effort, "fast": s.fast}),
                Ev::Model(m) => json!({"ev": "model", "model": m}),
                Ev::Session { id, history, .. } => json!({"ev": "session", "id": id, "history": history_json(history)}),
                Ev::Steered(t) => json!({"ev": "steered", "t": t}),
                Ev::Done => json!({"ev": "done"}),
            };
            send(v);
        }
    };
    emit(Ev::Session { id: a.session_id(), history: a.history(), forked: false });
    emit(Ev::State(a.session_state()));
    emit(Ev::Stats(a.stats()));
    send(json!({"ev": "ready", "cwd": std::env::current_dir().unwrap_or_default(), "auto": auto.load(Relaxed)}));
    for c in rx {
        match c["op"].as_str().unwrap_or("") {
            "prompt" => {
                let text = c["text"].as_str().unwrap_or("").to_string();
                if text.trim().is_empty() {
                    continue;
                }
                send(json!({"ev": "user", "t": text}));
                a.turn(text, &mut emit);
                emit(Ev::Stats(a.stats()));
                emit(Ev::Todos(a.todos()));
                send(json!({"ev": "idle"}));
            }
            "history" => emit(Ev::Session { id: a.session_id(), history: a.history(), forked: false }),
            "model" => a.select_model(c["name"].as_str().unwrap_or("").to_string(), &mut emit),
            "effort" => a.set_effort(c["value"].as_str().map(String::from), &mut emit),
            "compact" => a.compact_now(&mut emit),
            "clear" => match a.clear() {
                Ok(()) => emit(Ev::Session { id: a.session_id(), history: vec![], forked: false }),
                Err(e) => emit(Ev::Error(e)),
            },
            "resume" => a.resume(c["id"].as_str().unwrap_or(""), &mut emit),
            "models" => {
                // The same discovery the terminal UI does, without blocking commands.
                let list = models_of(&cfg);
                emit(Ev::Models(list.clone()));
                a.set_models(list, &mut |_| {});
            }
            _ => {}
        }
    }
    Ok(())
}

fn models_of(cfg: &config::Config) -> Vec<crate::api::ModelInfo> {
    let found = crate::providers::all(cfg);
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
    let mut list = crate::api::Api::new(cfg.clone()).models_within(Duration::from_secs(5)).unwrap_or_default();
    for h in others {
        let (name, ms) = h.join().unwrap_or_default();
        list.extend(ms.into_iter().map(|m| crate::api::ModelInfo { id: format!("{name}:{}", m.id), ctx: m.ctx }));
    }
    list
}

// ---- the server side: sessions, event logs, long polls ----

struct Log {
    events: VecDeque<(u64, Value)>,
    next: u64,
    busy: bool,
    title: String,
    alive: bool,
}

struct Session {
    sid: String,
    cwd: PathBuf,
    started: Instant,
    stdin: Mutex<ChildStdin>,
    child: Mutex<Child>,
    log: Mutex<Log>,
    news: Condvar,
}

impl Session {
    fn cmd(&self, v: Value) -> Res<()> {
        writeln!(self.stdin.lock().unwrap(), "{v}").map_err(|_| "this session has ended".to_string())
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let mut c = self.child.lock().unwrap_or_else(|e| e.into_inner());
        let _ = c.kill();
        let _ = c.wait();
    }
}

fn sessions() -> &'static Mutex<HashMap<String, Arc<Session>>> {
    static S: std::sync::OnceLock<Mutex<HashMap<String, Arc<Session>>>> = std::sync::OnceLock::new();
    S.get_or_init(Default::default)
}

fn new_sid() -> String {
    use ring::rand::SecureRandom;
    let mut b = [0u8; 8];
    let _ = ring::rand::SystemRandom::new().fill(&mut b);
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn open(cwd: &Path, resume: &str, auto: bool) -> Res<Arc<Session>> {
    let cwd = fs::canonicalize(cwd).map_err(|e| format!("{}: {e}", cwd.display()))?;
    if !cwd.is_dir() {
        return Err(format!("{} is not a folder", cwd.display()));
    }
    let log_dir = config::data_dir().join("app");
    let _ = fs::create_dir_all(&log_dir);
    let sid = new_sid();
    let mut c = Command::new(std::env::current_exe().map_err(|e| e.to_string())?);
    c.arg("__app_worker")
        .current_dir(&cwd)
        .env("ATOM_APP_RESUME", resume)
        .env("ATOM_APP_AUTO", if auto { "1" } else { "0" })
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(fs::File::create(log_dir.join(format!("worker-{sid}.log"))).map_or(Stdio::null(), Stdio::from));
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        c.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    let mut child = c.spawn().map_err(|e| format!("start a session: {e}"))?;
    let stdin = child.stdin.take().ok_or("no worker stdin")?;
    let stdout = child.stdout.take().ok_or("no worker stdout")?;
    let s = Arc::new(Session {
        sid: sid.clone(),
        cwd,
        started: Instant::now(),
        stdin: Mutex::new(stdin),
        child: Mutex::new(child),
        log: Mutex::new(Log { events: VecDeque::new(), next: 1, busy: false, title: String::new(), alive: true }),
        news: Condvar::new(),
    });
    let weak = Arc::downgrade(&s);
    thread::spawn(move || {
        let mut r = BufReader::new(stdout);
        let mut line = Vec::new();
        loop {
            line.clear();
            match r.read_until(b'\n', &mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
            let Ok(v) = serde_json::from_slice::<Value>(line.trim_ascii()) else { continue };
            if !v["ev"].is_string() {
                continue;
            }
            let Some(s) = weak.upgrade() else { return };
            s.push(v);
        }
        if let Some(s) = weak.upgrade() {
            s.push(json!({"ev": "ended"}));
            s.log.lock().unwrap().alive = false;
        }
    });
    sessions().lock().unwrap().insert(sid, s.clone());
    Ok(s)
}

impl Session {
    fn push(&self, v: Value) {
        let mut g = self.log.lock().unwrap();
        match v["ev"].as_str() {
            Some("user") => {
                g.busy = true;
                if g.title.is_empty() {
                    g.title = v["t"].as_str().unwrap_or("").lines().next().unwrap_or("").chars().take(80).collect();
                }
            }
            Some("idle") => g.busy = false,
            Some("session") => {
                if let Some(t) = v["history"].as_array().and_then(|h| h.iter().find(|m| m["role"] == "user")).and_then(|m| m["text"].as_str()) {
                    g.title = t.lines().next().unwrap_or("").chars().take(80).collect();
                }
            }
            _ => {}
        }
        // Consecutive text chunks stay separate events (clients may hold the
        // earlier one), but the log never grows without bound.
        let seq = g.next;
        g.next += 1;
        g.events.push_back((seq, v));
        if g.events.len() > KEEP {
            g.events.drain(..KEEP / 10);
        }
        drop(g);
        self.news.notify_all();
    }

    fn summary(&self) -> Value {
        let g = self.log.lock().unwrap();
        json!({"sid": self.sid, "cwd": self.cwd, "title": g.title, "busy": g.busy, "alive": g.alive, "seq": g.next - 1, "age_s": self.started.elapsed().as_secs()})
    }

    /// Events after `after`, waiting up to `wait` for the first one.
    fn events(&self, after: u64, wait: Duration) -> Value {
        let deadline = Instant::now() + wait.min(MAX_WAIT);
        let mut g = self.log.lock().unwrap();
        loop {
            if g.next - 1 > after || !g.alive {
                break;
            }
            let Some(left) = deadline.checked_duration_since(Instant::now()) else { break };
            g = self.news.wait_timeout(g, left).unwrap().0;
        }
        let first = g.events.front().map_or(g.next, |e| e.0);
        // Fell behind the kept window: start over from a fresh history.
        let reset = after + 1 < first;
        if reset {
            drop(g);
            let _ = self.cmd(json!({"op": "history"}));
            g = self.log.lock().unwrap();
        }
        let list: Vec<Value> = g.events.iter().filter(|(s, _)| reset || *s > after).take(5000).map(|(s, v)| {
            let mut v = v.clone();
            v["seq"] = (*s).into();
            v
        }).collect();
        let last = list.last().and_then(|v| v["seq"].as_u64()).unwrap_or(after.max(first.saturating_sub(1)));
        json!({"events": list, "next": last, "reset": reset, "busy": g.busy, "alive": g.alive})
    }
}

/// Where this computer's sessions have been: folders, newest first.
fn recent_projects() -> Vec<Value> {
    let root = config::data_dir().join("sessions");
    let mut seen: HashMap<String, std::time::SystemTime> = HashMap::new();
    for e in fs::read_dir(&root).into_iter().flatten().flatten() {
        let d = e.path();
        let Ok(cwd) = fs::read_to_string(d.join("cwd")) else { continue };
        let Ok(when) = fs::metadata(d.join("state.json")).and_then(|m| m.modified()) else { continue };
        if !Path::new(&cwd).is_dir() {
            continue;
        }
        let t = seen.entry(cwd).or_insert(when);
        if when > *t {
            *t = when;
        }
    }
    let mut v: Vec<_> = seen.into_iter().collect();
    v.sort_by(|a, b| b.1.cmp(&a.1));
    v.into_iter()
        .take(30)
        .map(|(p, _)| {
            let name = Path::new(&p).file_name().map_or(p.clone(), |n| n.to_string_lossy().into_owned());
            json!({"path": p, "name": name})
        })
        .collect()
}

fn list_dir(path: &Path) -> Res<Value> {
    let path = fs::canonicalize(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut dirs: Vec<(String, bool)> = fs::read_dir(&path)
        .map_err(|e| format!("{}: {e}", path.display()))?
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .filter_map(|e| {
            let n = e.file_name().to_string_lossy().into_owned();
            (!n.starts_with('.') && !n.starts_with('$')).then(|| (n, e.path().join(".git").exists()))
        })
        .collect();
    dirs.sort_by_key(|d| d.0.to_lowercase());
    dirs.truncate(500);
    Ok(json!({
        "path": path,
        "parent": path.parent(),
        "git": path.join(".git").exists(),
        "dirs": dirs.into_iter().map(|(n, g)| json!({"name": n, "git": g})).collect::<Vec<_>>(),
    }))
}

fn get(i: &Value) -> Res<Arc<Session>> {
    let sid = i["sid"].as_str().unwrap_or("");
    sessions().lock().unwrap().get(sid).cloned().ok_or_else(|| "no such session (the computer may have restarted atom serve)".into())
}

/// One `/app/...` request from a paired device.
pub fn route(path: &str, i: &Value, default_cwd: &Path) -> Res<Value> {
    match path {
        "/app/info" => Ok(json!({
            "name": crate::cluster::host_name(),
            "os": std::env::consts::OS,
            "version": env!("CARGO_PKG_VERSION"),
            "home": config::home(),
            "cwd": default_cwd,
            "signed_in": config::load().is_some(),
            "model": config::load().map(|c| c.model),
            "projects": recent_projects(),
            "open": sessions().lock().unwrap().values().map(|s| s.summary()).collect::<Vec<_>>(),
        })),
        "/app/ls" => list_dir(&i["path"].as_str().map_or_else(config::home, PathBuf::from)),
        "/app/sessions" => {
            let cwd = i["cwd"].as_str().map_or_else(|| default_cwd.to_path_buf(), PathBuf::from);
            let list = crate::agent::list_sessions(&cwd);
            Ok(json!({"sessions": list.into_iter().map(|s| json!({"id": s.id, "title": s.title, "age": s.age})).collect::<Vec<_>>()}))
        }
        "/app/open" => {
            let cwd = i["cwd"].as_str().map_or_else(|| default_cwd.to_path_buf(), PathBuf::from);
            let s = open(&cwd, i["resume"].as_str().unwrap_or(""), i["auto"].as_bool().unwrap_or(false))?;
            Ok(s.summary())
        }
        "/app/running" => Ok(json!({"open": sessions().lock().unwrap().values().map(|s| s.summary()).collect::<Vec<_>>()})),
        "/app/events" => {
            let s = get(i)?;
            let wait = Duration::from_millis(i["wait_ms"].as_u64().unwrap_or(20_000));
            Ok(s.events(i["after"].as_u64().unwrap_or(0), wait))
        }
        "/app/send" => {
            let s = get(i)?;
            s.cmd(json!({"op": "prompt", "text": i["text"]}))?;
            Ok(json!({"ok": true}))
        }
        "/app/answer" => {
            get(i)?.cmd(json!({"op": "answer", "ask": i["ask"], "value": i["value"]}))?;
            Ok(json!({"ok": true}))
        }
        "/app/cmd" => {
            // cancel, auto, model, effort, compact, clear, resume, models, history
            let op = i["op"].as_str().unwrap_or("");
            if !matches!(op, "cancel" | "auto" | "model" | "effort" | "compact" | "clear" | "resume" | "models" | "history") {
                return Err(format!("unknown op `{op}`"));
            }
            let mut c = i.clone();
            if let Some(o) = c.as_object_mut() {
                o.remove("sid");
            }
            get(i)?.cmd(c)?;
            Ok(json!({"ok": true}))
        }
        "/app/close" => {
            let sid = i["sid"].as_str().unwrap_or("");
            sessions().lock().unwrap().remove(sid);
            Ok(json!({"ok": true}))
        }
        _ => Err("unknown path".into()),
    }
}

/// End every app session (the server is stopping).
pub fn close_all() {
    sessions().lock().unwrap().clear();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_events_carry_edit_inputs_only() {
        let edit = json!({"path": "a.rs", "old_string": "x", "new_string": "y", "replace_all": true, "edits": [{"old_string": "p", "new_string": "q", "replace_all": false}]});
        let v = tool_json("tool", "t1".into(), "edit", &edit);
        assert_eq!(v["input"], json!({"path": "a.rs", "old_string": "x", "new_string": "y", "edits": [{"old_string": "p", "new_string": "q"}]}));
        assert_eq!((v["ev"].as_str(), v["name"].as_str()), (Some("tool"), Some("edit")));
        let w = tool_json("call", "t2".into(), "write", &json!({"path": "n.txt", "content": "z".repeat(40 << 10)}));
        let content = w["input"]["content"].as_str().unwrap();
        assert!(content.len() < 17 << 10 && content.ends_with("KB more]"));
        assert_eq!(tool_json("tool", "t3".into(), "patch", &json!({"diff": "@@"}))["input"], json!({"diff": "@@"}));
        assert!(tool_json("tool", "t4".into(), "bash", &json!({"command": "ls"})).get("input").is_none());
        // History entries get the same input.
        let h = history_json(vec![Past::Call { round: 1, id: "c".into(), name: "edit".into(), input: edit, result: Some((true, "ok".into())) }]);
        assert_eq!((h[0]["role"].as_str(), h[0]["input"]["path"].as_str(), h[0]["ok"].as_bool()), (Some("tool"), Some("a.rs"), Some(true)));
        assert!(h[0].get("ev").is_none());
    }
}
