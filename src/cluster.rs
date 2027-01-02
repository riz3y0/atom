//! Clustering: pair atom on two machines (on a LAN or Tailscale) so an agent
//! can use the other machine's tools, whatever its OS, and talk to the model
//! there.
//!
//! `atom serve` listens on the machine's Tailscale address (or `--addr`) and
//! shows a one-time pairing code; `atom pair <address> <code>` on the other
//! machine pairs them. Pairing is an X25519 key exchange authenticated by the
//! code: neither the code nor the resulting secret crosses the network, so
//! recording the exchange doesn't reveal the secret. Every request after
//! that is signed with the shared secret (HMAC-SHA256), valid for 60 seconds
//! and never accepted twice, and its body and answer are encrypted
//! (ChaCha20-Poly1305, a fresh key for each). A paired machine has full access
//! to the serving one (commands, files, its model) unless it runs `atom serve
//! --read-only`: pair only machines you control. The network still sees who talks, when, how much and which path.

use crate::Res;
use crate::agent::{Agent, Ev};
use crate::config::{self, Config};
use crate::tools::{self, Ctx};
use ring::rand::{SecureRandom, SystemRandom};
use ring::{aead, agreement, hmac};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use std::{fs, thread};

const PORT: u16 = 7477;
const CODE_TTL: Duration = Duration::from_secs(300);
const SKEW_MS: u64 = 60_000;
const IO_TIMEOUT: Duration = Duration::from_secs(30);
/// Longest a request's headers, then the whole request, may take to arrive.
const HEAD_TIMEOUT: Duration = Duration::from_secs(30);
const REQ_TIMEOUT: Duration = Duration::from_secs(120);
/// Connections served at once; more are closed (each one takes a thread and two descriptors).
const MAX_CONNS: usize = 100;
const MAX_HEADER_LINE: usize = 8 << 10;
const MAX_HEADERS: usize = 64;
const MAX_PAIR_BODY: usize = 64 << 10;
const MAX_REQ_BODY: usize = 16 << 20;
const MAX_ANSWER: u64 = 64 << 20;

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn unhex(s: &str) -> Option<Vec<u8>> {
    (s.len() % 2 == 0).then_some(())?;
    (0..s.len()).step_by(2).map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok()).collect()
}

fn mac(key: &[u8], parts: &[&[u8]]) -> Vec<u8> {
    let k = hmac::Key::new(hmac::HMAC_SHA256, key);
    let mut c = hmac::Context::with_key(&k);
    for p in parts {
        c.update(p);
        c.update(b"\n");
    }
    c.sign().as_ref().to_vec()
}

/// Constant-time check of a tag.
fn check(key: &[u8], parts: &[&[u8]], tag: &str) -> bool {
    let Some(tag) = unhex(tag) else { return false };
    let k = hmac::Key::new(hmac::HMAC_SHA256, key);
    let mut data = vec![];
    for p in parts {
        data.extend_from_slice(p);
        data.push(b'\n');
    }
    hmac::verify(&k, &data, &tag).is_ok()
}

/// ChaCha20-Poly1305 with a key used for one message only, so the nonce can be zero.
fn cipher(key: &[u8]) -> Option<(aead::LessSafeKey, aead::Nonce)> {
    let k = aead::UnboundKey::new(&aead::CHACHA20_POLY1305, key).ok()?;
    Some((aead::LessSafeKey::new(k), aead::Nonce::assume_unique_for_key([0; 12])))
}

/// `about` isn't secret, but `open` fails when it differs.
fn seal(key: &[u8], about: &str, mut data: Vec<u8>) -> Option<Vec<u8>> {
    let (k, n) = cipher(key)?;
    k.seal_in_place_append_tag(n, aead::Aad::from(about.as_bytes()), &mut data).ok()?;
    Some(data)
}

fn open(key: &[u8], about: &str, mut data: Vec<u8>) -> Option<Vec<u8>> {
    let (k, n) = cipher(key)?;
    let len = k.open_in_place(n, aead::Aad::from(about.as_bytes()), &mut data).ok()?.len();
    data.truncate(len);
    Some(data)
}

/// The key of one request's body: `nonce` is random and never accepted twice.
fn request_key(secret: &[u8], time: &str, nonce: &str) -> Vec<u8> {
    mac(secret, &[b"atom request", time.as_bytes(), nonce.as_bytes()])
}

/// The key of the answer to the request signed `sig`, so an answer fits no other request.
fn reply_key(secret: &[u8], sig: &str) -> Vec<u8> {
    mac(secret, &[b"atom reply", sig.as_bytes()])
}

pub(crate) fn host_name() -> String {
    let n = std::env::var("HOSTNAME")
        .or_else(|_| std::env::var("COMPUTERNAME"))
        .ok()
        .or_else(|| fs::read_to_string("/etc/hostname").ok())
        .or_else(|| std::process::Command::new("hostname").output().ok().map(|o| String::from_utf8_lossy(&o.stdout).into_owned()))
        .unwrap_or_else(|| "atom".into());
    let n: String = n.trim().chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' { c.to_ascii_lowercase() } else { '-' }).collect();
    if n.is_empty() { "atom".into() } else { n }
}

// ---- config: "peers": {name: {"url"?, "secret", "accept"?}} ----
// With "url", "secret" signs our requests to that machine and lets nothing in:
// only `atom serve` grants access. "accept" is the secret of a machine paired
// both ways; without "url" (it only calls us), "secret" is the accepted one.

/// Tests point this at a temporary folder.
static DIR: Mutex<Option<std::path::PathBuf>> = Mutex::new(None);

fn config_path() -> std::path::PathBuf {
    DIR.lock().unwrap().clone().unwrap_or_else(config::config_dir).join("config.json")
}

fn config_json() -> Value {
    fs::read_to_string(config_path()).ok().and_then(|s| serde_json::from_str(&s).ok()).filter(Value::is_object).unwrap_or_else(|| json!({}))
}

fn save_peer(name: &str, peer: Value) -> Res<()> {
    // An invalid file is an error here, never replaced.
    let mut v = config::read_config(&config_path())?;
    v["peers"][name] = peer;
    config::save_config(&config_path(), &v)
}

/// Devices allowed for this process only: the desktop app's own `atom serve --local`.
static LOCAL_PEERS: Mutex<Vec<(String, Vec<u8>)>> = Mutex::new(Vec::new());

fn peers() -> Vec<(String, Value)> {
    config_json()["peers"].as_object().map(|o| o.iter().map(|(k, v)| (k.clone(), v.clone())).collect()).unwrap_or_default()
}

/// The secret a peer signs its requests to this machine with, if it may make any.
fn accepted(p: &Value) -> Option<&str> {
    p["accept"].as_str().or_else(|| if p["url"].is_null() { p["secret"].as_str() } else { None })
}

fn peer_named(name: &str) -> Option<Value> {
    peers().into_iter().find(|(n, _)| n == name).map(|(_, p)| p)
}

/// Machines this one can reach (paired with `atom pair`).
pub fn reachable() -> Vec<String> {
    peers().into_iter().filter(|(_, p)| p["url"].is_string()).map(|(n, _)| n).collect()
}

// ---- the server ----

struct Server {
    /// When it started: a request signed before may have been answered by an earlier run.
    started: u64,
    code: Mutex<Option<(String, Instant, u32)>>,
    seen: Mutex<HashMap<String, u64>>,
    agents: Mutex<HashMap<String, Arc<Mutex<Agent>>>>,
    ctxs: Mutex<HashMap<String, Ctx>>,
    cfg: Option<Config>,
    cwd: std::path::PathBuf,
    /// Paired machines may only read the files in `cwd`.
    read_only: bool,
}

/// The Tailscale address, when Tailscale is up.
fn tailscale_ip() -> Option<String> {
    let o = std::process::Command::new("tailscale").args(["ip", "-4"]).output().ok()?;
    let ip = String::from_utf8_lossy(&o.stdout).lines().next()?.trim().to_string();
    (o.status.success() && !ip.is_empty()).then_some(ip)
}

/// `atom serve --local`: for the desktop app on this computer. Listens on
/// loopback only, and instead of a pairing code prints one JSON line with the
/// address and a secret that lives only as long as this process.
pub fn serve_local(port: u16) -> Res<()> {
    let listener = TcpListener::bind(("127.0.0.1", port)).map_err(|e| format!("listen on 127.0.0.1:{port}: {e}"))?;
    let addr = listener.local_addr().map_err(|e| e.to_string())?;
    let mut secret = [0u8; 32];
    SystemRandom::new().fill(&mut secret).map_err(|_| "no randomness")?;
    LOCAL_PEERS.lock().unwrap().push(("local-app".into(), secret.to_vec()));
    let srv = Arc::new(Server {
        started: config::now_ms(),
        code: Mutex::new(None),
        seen: Mutex::default(),
        agents: Mutex::default(),
        ctxs: Mutex::default(),
        cfg: config::load(),
        cwd: std::env::current_dir().map_err(|e| e.to_string())?,
        read_only: false,
    });
    println!("{}", json!({"url": format!("http://{addr}"), "peer": "local-app", "secret": hex(&secret), "name": host_name(), "version": env!("CARGO_PKG_VERSION")}));
    let _ = std::io::stdout().flush();
    // The app holds our stdin: when it closes (the app quit or crashed), stop.
    thread::spawn(|| {
        let _ = std::io::copy(&mut std::io::stdin(), &mut std::io::sink());
        crate::app::close_all();
        std::process::exit(0);
    });
    accept(listener, srv);
    Ok(())
}

pub fn serve(addr: Option<String>, read_only: bool) -> Res<()> {
    let addr = match addr {
        Some(a) if a.contains(':') => a,
        Some(a) => format!("{a}:{PORT}"),
        None => format!("{}:{PORT}", tailscale_ip().ok_or("Tailscale isn't running here; pass --addr <this machine's LAN address> (atom never listens on every interface by itself)")?),
    };
    let listener = TcpListener::bind(&addr).map_err(|e| format!("listen on {addr}: {e}"))?;
    let srv = Arc::new(Server {
        started: config::now_ms(),
        code: Mutex::new(None),
        seen: Mutex::default(),
        agents: Mutex::default(),
        ctxs: Mutex::default(),
        cfg: config::load(),
        cwd: std::env::current_dir().map_err(|e| e.to_string())?,
        read_only,
    });
    let code = new_code()?;
    *srv.code.lock().unwrap() = Some((code.clone(), Instant::now(), 0));
    println!("atom serving {} on {addr} ({})", host_name(), std::env::consts::OS);
    println!("pair another machine within 5 minutes:  atom pair {addr} {code}");
    if read_only {
        println!("paired machines can only read files in {}. ctrl+c stops.", srv.cwd.display());
    } else {
        println!("or, in the Atom app: Add computer → address {addr}, code {code}");
        println!("paired machines get full access here (commands, files, the model). ctrl+c stops.");
    }
    let allowed: Vec<String> = peers().into_iter().filter(|(_, p)| accepted(p).is_some()).map(|(n, _)| n).collect();
    if !allowed.is_empty() {
        println!("already paired: {} (atom unpair NAME removes one)", allowed.join(", "));
    }
    accept(listener, srv);
    Ok(())
}

fn accept(listener: TcpListener, srv: Arc<Server>) {
    let open = Arc::new(());
    for s in listener.incoming() {
        let Ok(s) = s else {
            // Out of descriptors, say: retrying at once would spin.
            thread::sleep(Duration::from_millis(50));
            continue;
        };
        if Arc::strong_count(&open) > MAX_CONNS {
            continue;
        }
        let (srv, permit) = (srv.clone(), open.clone());
        // Not thread::spawn: it panics when no thread can be made, which would end the server.
        let _ = thread::Builder::new().spawn(move || {
            let _permit = permit;
            let _ = handle(&srv, s);
        });
    }
}

/// 12 characters from an alphabet without look-alikes, valid for 5 minutes and
/// 5 tries. The proof made with it crosses the network, where a listener can
/// test guesses offline: 8 characters (40 bits) fell to a GPU within the 5
/// minutes, 59 bits don't.
fn new_code() -> Res<String> {
    const A: &[u8] = b"abcdefghjkmnpqrstuvwxyz23456789";
    let mut b = [0u8; 12];
    SystemRandom::new().fill(&mut b).map_err(|_| "no randomness")?;
    Ok(b.iter().map(|x| A[*x as usize % A.len()] as char).collect())
}

fn json_of(r: crate::http::Response) -> Value {
    r.into_string().ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default()
}

fn reply(s: &mut TcpStream, code: u16, v: &Value) -> Res<()> {
    send(s, code, "application/json", v.to_string().as_bytes())
}

fn send(s: &mut TcpStream, code: u16, kind: &str, body: &[u8]) -> Res<()> {
    write!(s, "HTTP/1.1 {code} X\r\ncontent-type: {kind}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n", body.len())
        .and_then(|_| s.write_all(body))
        .map_err(|e| e.to_string())
}

fn new_nonce() -> String {
    let mut b = [0u8; 16];
    let _ = SystemRandom::new().fill(&mut b);
    hex(&b)
}

fn sanitize_peer(peer: &str) -> String {
    let s: String = peer.chars().map(|c| if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') { c } else { '_' }).collect();
    if s.is_empty() { "peer".into() } else { s }
}

/// A connection whose reads all end by `until`, however slowly bytes trickle in.
struct Timed {
    s: TcpStream,
    until: Instant,
}

impl Read for Timed {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let left = self.until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(std::io::ErrorKind::TimedOut.into());
        }
        self.s.set_read_timeout(Some(left.min(IO_TIMEOUT)))?;
        self.s.read(buf)
    }
}

fn read_bounded_line(r: &mut BufReader<Timed>, max: usize) -> Res<String> {
    let mut line = String::new();
    let n = r.take((max + 1) as u64).read_line(&mut line).map_err(|e| e.to_string())?;
    if n > max {
        return Err("header line too long".into());
    }
    Ok(line)
}

fn read_body(r: &mut BufReader<Timed>, len: usize) -> Res<Vec<u8>> {
    let mut body = Vec::with_capacity(len.min(64 << 10));
    r.take(len as u64).read_to_end(&mut body).map_err(|e| e.to_string())?;
    if body.len() != len {
        return Err("truncated request body".into());
    }
    Ok(body)
}

fn handle(srv: &Server, s: TcpStream) -> Res<()> {
    let _ = s.set_write_timeout(Some(IO_TIMEOUT));
    let start = Instant::now();
    let mut r = BufReader::new(Timed { s: s.try_clone().map_err(|e| e.to_string())?, until: start + HEAD_TIMEOUT });
    let mut w = s;
    let line = match read_bounded_line(&mut r, MAX_HEADER_LINE) {
        Ok(l) => l,
        Err(e) => return reply(&mut w, 431, &json!({"error": e})),
    };
    let path = line.split_whitespace().nth(1).unwrap_or("").to_string();
    let mut h: HashMap<String, String> = HashMap::new();
    let mut count = 0usize;
    loop {
        let l = match read_bounded_line(&mut r, MAX_HEADER_LINE) {
            Ok(l) => l,
            Err(e) => return reply(&mut w, 431, &json!({"error": e})),
        };
        if l.is_empty() || l == "\r\n" || l == "\n" {
            break;
        }
        count += 1;
        if count > MAX_HEADERS {
            return reply(&mut w, 431, &json!({"error": "too many headers"}));
        }
        if let Some((k, v)) = l.split_once(':') {
            h.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    let len: usize = match h.get("content-length") {
        Some(v) => match v.parse() {
            Ok(n) => n,
            Err(_) => return reply(&mut w, 400, &json!({"error": "bad content-length"})),
        },
        None => 0,
    };
    if path == "/pair" {
        if len > MAX_PAIR_BODY {
            return reply(&mut w, 413, &json!({"error": "payload too large"}));
        }
        let body = read_body(&mut r, len)?;
        return match pair_accept(srv, &body) {
            Ok(v) => reply(&mut w, 200, &v),
            Err(e) => reply(&mut w, 403, &json!({"error": e})),
        };
    }
    // Verify auth headers and enforce body size cap BEFORE allocating body buffers.
    let auth = match verify_headers(srv, &h) {
        Ok(a) => a,
        Err(e) => {
            // Closing with unread request bytes resets the connection and can drop this reply, so
            // send it and end our side first, then briefly discard what the client still sends.
            // Draining before replying stalled for IO_TIMEOUT when the body never came.
            let res = reply(&mut w, 401, &json!({"error": e}));
            let _ = w.shutdown(std::net::Shutdown::Write);
            r.get_mut().until = Instant::now() + Duration::from_secs(1);
            let _ = std::io::copy(&mut r.by_ref().take(len.min(MAX_PAIR_BODY) as u64), &mut std::io::sink());
            return res;
        }
    };
    if len > MAX_REQ_BODY {
        return reply(&mut w, 413, &json!({"error": "payload too large"}));
    }
    r.get_mut().until = start + REQ_TIMEOUT;
    let body = read_body(&mut r, len)?;
    let peer = match verify_body(srv, &auth, &path, &body) {
        Ok(p) => p,
        Err(e) => return reply(&mut w, 401, &json!({"error": e})),
    };
    // Only the desktop app on this computer may talk in the clear, over loopback.
    let sealed = h.get("x-atom-enc").is_some_and(|v| v == "1");
    if !sealed && !auth.local {
        return reply(&mut w, 426, &json!({"error": "unencrypted requests are refused: update atom (or the Atom app) on the device that sent this"}));
    }
    let body = if sealed {
        let key = request_key(&auth.secret, &auth.time, &auth.nonce);
        match open(&key, &path, body) {
            Some(b) => b,
            None => return reply(&mut w, 400, &json!({"error": "unreadable request"})),
        }
    } else {
        body
    };
    let reply = |w: &mut TcpStream, code: u16, v: &Value| {
        if !sealed {
            return reply(w, code, v);
        }
        let body = seal(&reply_key(&auth.secret, &auth.sig), &code.to_string(), v.to_string().into_bytes()).ok_or("encryption failed")?;
        send(w, code, "application/octet-stream", &body)
    };
    let i: Value = serde_json::from_slice(&body).unwrap_or_default();
    if srv.read_only && (path == "/ask" || path.starts_with("/app/")) {
        return reply(&mut w, 400, &json!({"error": "this computer only shares its files (atom serve --read-only)"}));
    }
    if path.starts_with("/app/") {
        let _ = peer;
        return match crate::app::route(&path, &i, &srv.cwd) {
            Ok(v) => reply(&mut w, 200, &v),
            Err(e) => reply(&mut w, 400, &json!({"error": e})),
        };
    }
    let out = match path.as_str() {
        "/info" => json!({"name": host_name(), "os": std::env::consts::OS, "cwd": srv.cwd, "shell": tools::shell().2, "model": srv.cfg.as_ref().map(|c| c.model.clone())}),
        "/run" if i["tool"] == "peer" => json!({"ok": false, "out": "peer calls don't chain through another machine"}),
        "/run" => {
            let ctx = {
                let mut g = srv.ctxs.lock().unwrap();
                g.entry(peer.clone())
                    .or_insert_with(|| {
                        let mut c = Ctx::new(srv.cwd.clone());
                        c.spill = config::scratch_root().join(format!("peer-{}", sanitize_peer(&peer)));
                        c
                    })
                    .clone()
            };
            let tool = i["tool"].as_str().unwrap_or("");
            if srv.read_only && !tools::stays_in_folder(tool, &i["input"], &ctx) {
                return reply(&mut w, 200, &json!({"ok": false, "out": "not allowed: this computer only shares reading the files in its folder (atom serve --read-only)"}));
            }
            let (ok, out) = tools::run(tool, &i["input"], &ctx, &AtomicBool::new(false), &|_| {});
            json!({"ok": ok, "out": out})
        }
        "/ask" => match ask_here(srv, &peer, i["text"].as_str().unwrap_or("")) {
            Ok(t) => json!({"ok": true, "out": t}),
            Err(e) => json!({"ok": false, "out": e}),
        },
        _ => return reply(&mut w, 404, &json!({"error": "unknown path"})),
    };
    reply(&mut w, 200, &out)
}

struct PendingAuth {
    peer: String,
    secret: Vec<u8>,
    time: String,
    nonce: String,
    sig: String,
    /// The desktop app of this computer.
    local: bool,
}

/// Stage 1 auth: validate headers, peer identity, timestamp freshness, and replay cache
/// before reading or allocating the request body.
fn verify_headers(srv: &Server, h: &HashMap<String, String>) -> Result<PendingAuth, String> {
    let (Some(peer), Some(time), Some(nonce), Some(sig)) = (h.get("x-atom-peer"), h.get("x-atom-time"), h.get("x-atom-nonce"), h.get("x-atom-sig")) else {
        return Err("unsigned request".into());
    };
    let local = LOCAL_PEERS.lock().unwrap().iter().find(|(n, _)| n == peer).map(|(_, s)| s.clone());
    let is_local = local.is_some();
    let secret = local
        .or_else(|| peer_named(peer).and_then(|p| accepted(&p).and_then(unhex)))
        .ok_or("unknown peer; pair first")?;
    let t: u64 = time.parse().map_err(|_| "bad time")?;
    // One spelling per tag: the same bytes in other hex (upper case) are still a replay.
    let sig = hex(&unhex(sig).ok_or("bad signature")?);
    if config::now_ms().abs_diff(t) > SKEW_MS || t < srv.started {
        return Err("request too old (or the clocks differ by more than a minute)".into());
    }
    if srv.seen.lock().unwrap().contains_key(&sig) {
        return Err("replayed request".into());
    }
    Ok(PendingAuth {
        peer: peer.clone(),
        secret,
        time: time.clone(),
        nonce: nonce.clone(),
        sig,
        local: is_local,
    })
}

/// Stage 2 auth: check HMAC over headers + body and record replay tag.
fn verify_body(srv: &Server, a: &PendingAuth, path: &str, body: &[u8]) -> Result<String, String> {
    if !check(&a.secret, &[a.peer.as_bytes(), path.as_bytes(), a.time.as_bytes(), a.nonce.as_bytes(), body], &a.sig) {
        return Err("bad signature".into());
    }
    // The time now, and kept past the slowest body: headers sent in time with a held-back
    // body mustn't outlive the record of the same request.
    let now = config::now_ms();
    let mut seen = srv.seen.lock().unwrap();
    seen.retain(|_, at| now.abs_diff(*at) < 2 * SKEW_MS + REQ_TIMEOUT.as_millis() as u64);
    if seen.insert(a.sig.clone(), now).is_some() {
        return Err("replayed request".into());
    }
    Ok(a.peer.clone())
}

/// An encrypted, signed request; also its signature, which the answer's key comes from.
fn signed(url: &str, path: &str, me: &str, secret: &[u8], body: &str, time: &str, nonce: &str) -> Res<(crate::http::Request, Vec<u8>, String)> {
    let body = seal(&request_key(secret, time, nonce), path, body.as_bytes().to_vec()).ok_or("encryption failed")?;
    let sig = hex(&mac(secret, &[me.as_bytes(), path.as_bytes(), time.as_bytes(), nonce.as_bytes(), &body]));
    let req = crate::api::shared_http()
        .post(&format!("{url}{path}"))
        .set("x-atom-peer", me)
        .set("x-atom-time", time)
        .set("x-atom-nonce", nonce)
        .set("x-atom-enc", "1")
        .set("x-atom-sig", &sig);
    Ok((req, body, sig))
}

/// The answer to the request signed `sig`. In the clear come only refusals made before the
/// other side knew who asked, and whatever someone in between makes up: never a result.
fn answer(r: Result<crate::http::Response, crate::http::Error>, secret: &[u8], sig: &str) -> Result<Value, (u16, String)> {
    let (code, r) = match r {
        Ok(r) => (r.status(), r),
        Err(crate::http::Error::Status(c, r)) => (c, r),
        Err(e) => return Err((0, e.to_string())),
    };
    let mut data = vec![];
    r.into_reader().take(MAX_ANSWER).read_to_end(&mut data).map_err(|e| (0, e.to_string()))?;
    let (v, sealed): (Value, bool) = match open(&reply_key(secret, sig), &code.to_string(), data.clone()) {
        Some(b) => (serde_json::from_slice(&b).unwrap_or_default(), true),
        None => (serde_json::from_slice(&data).unwrap_or_default(), false),
    };
    match (code, sealed) {
        (200, true) => Ok(v),
        (200, false) => Err((code, "its answer isn't encrypted with our key: update atom there".into())),
        _ => Err((code, v["error"].as_str().unwrap_or("").chars().filter(|c| !c.is_control()).take(300).collect())),
    }
}

/// One conversation per peer, so the models can go back and forth.
fn ask_here(srv: &Server, peer: &str, text: &str) -> Res<String> {
    let cfg = srv.cfg.clone().ok_or("this machine isn't logged in to a model provider (run atom login here)")?;
    let a = {
        let mut g = srv.agents.lock().unwrap();
        match g.get(peer) {
            Some(a) => a.clone(),
            None => {
                let a = Arc::new(Mutex::new(Agent::new(cfg, false, Arc::new(AtomicBool::new(true)), Arc::default())?));
                g.insert(peer.to_string(), a.clone());
                a
            }
        }
    };
    let mut a = a.lock().unwrap();
    let (mut last, mut err) = (String::new(), None);
    a.turn(format!("[message from the atom on {peer}] {text}"), &mut |e| match e {
        Ev::TextStart => last.clear(),
        Ev::Text(t) => last.push_str(&t),
        Ev::Error(e) => err = Some(e),
        _ => {}
    });
    match (last.trim(), err) {
        ("", Some(e)) => Err(e),
        (t, _) => Ok(t.to_string()),
    }
}

// ---- pairing ----

fn keypair() -> Res<(agreement::EphemeralPrivateKey, Vec<u8>)> {
    let k = agreement::EphemeralPrivateKey::generate(&agreement::X25519, &SystemRandom::new()).map_err(|_| "key generation failed")?;
    let p = k.compute_public_key().map_err(|_| "key generation failed")?.as_ref().to_vec();
    Ok((k, p))
}

fn derive(k: agreement::EphemeralPrivateKey, theirs: &[u8], code: &str, client: &[u8], server: &[u8]) -> Res<Vec<u8>> {
    agreement::agree_ephemeral(k, &agreement::UnparsedPublicKey::new(&agreement::X25519, theirs), |shared| mac(code.as_bytes(), &[b"atom pair", shared, client, server]))
        .map_err(|_| "key exchange failed".into())
}

/// The serving side: check the code proof, answer with ours, keep the secret.
fn pair_accept(srv: &Server, body: &[u8]) -> Res<Value> {
    let i: Value = serde_json::from_slice(body).map_err(|e| e.to_string())?;
    let mut g = srv.code.lock().unwrap();
    let Some((code, at, tries)) = g.as_mut() else { return Err("no pairing code is active; restart atom serve for a new one".into()) };
    if at.elapsed() > CODE_TTL || *tries >= 5 {
        *g = None;
        return Err("the pairing code expired; restart atom serve for a new one".into());
    }
    let (name, theirs) = (i["name"].as_str().unwrap_or(""), unhex(i["key"].as_str().unwrap_or("")).ok_or("bad key")?);
    if !check(code.as_bytes(), &[b"client", name.as_bytes(), &theirs], i["proof"].as_str().unwrap_or("")) {
        *tries += 1;
        return Err("wrong pairing code".into());
    }
    let code = code.clone();
    *g = None;
    drop(g);
    let (k, ours) = keypair()?;
    let secret = derive(k, &theirs, &code, &theirs, &ours)?;
    let me = host_name();
    // A machine we already use keeps its address and our key to it.
    let entry = match peer_named(name).filter(|p| p["url"].is_string()) {
        Some(mut p) => {
            p["accept"] = hex(&secret).into();
            p
        }
        None => json!({"secret": hex(&secret)}),
    };
    save_peer(name, entry)?;
    println!("paired with {name}");
    Ok(json!({"name": me, "key": hex(&ours), "proof": hex(&mac(code.as_bytes(), &[b"server", me.as_bytes(), &ours]))}))
}

/// `atom pair <address> <code>`, on the machine that will use the other one.
pub fn pair(addr: &str, code: &str) -> Res<()> {
    // Codes are lowercase; phones like to capitalise and space them.
    let code = &code.trim().to_lowercase().replace([' ', '-'], "");
    // Whoever answers isn't trusted yet: no terminal escapes from their error text.
    let plain = |e: &str| e.chars().filter(|c| !c.is_control()).collect::<String>();
    let url = if addr.starts_with("http") { addr.trim_end_matches('/').to_string() } else if addr.contains(':') { format!("http://{addr}") } else { format!("http://{addr}:{PORT}") };
    let (k, ours) = keypair()?;
    let me = host_name();
    let body = json!({"name": me, "key": hex(&ours), "proof": hex(&mac(code.as_bytes(), &[b"client", me.as_bytes(), &ours]))});
    let r = match crate::api::shared_http().post(&format!("{url}/pair")).send_string(&body.to_string()) {
        Ok(r) => r,
        Err(crate::http::Error::Status(_, r)) => return Err(json_of(r)["error"].as_str().map(plain).unwrap_or_else(|| "pairing refused".into())),
        Err(e) => return Err(format!("{url}: {e}")),
    };
    let v: Value = json_of(r);
    let (name, theirs) = (v["name"].as_str().unwrap_or("peer").to_string(), unhex(v["key"].as_str().unwrap_or("")).ok_or("bad key")?);
    // The other side proves it knew the code too: no one in the middle.
    if !check(code.as_bytes(), &[b"server", name.as_bytes(), &theirs], v["proof"].as_str().unwrap_or("")) {
        return Err("the other machine couldn't prove it has the code; not pairing".into());
    }
    let secret = derive(k, &theirs, code, &ours, &theirs)?;
    let mut entry = json!({"url": url, "secret": hex(&secret)});
    // Access it was given here before stays.
    if let Some(theirs) = peer_named(&name).as_ref().and_then(accepted) {
        entry["accept"] = theirs.into();
    }
    save_peer(&name, entry)?;
    println!("paired with {name} at {url}; agents here can now use it with the peer tool");
    Ok(())
}

/// `atom unpair <name>`: works at once, also for an `atom serve` that is running.
pub fn unpair(name: &str) -> Res<()> {
    let mut v = config::read_config(&config_path())?;
    if v["peers"].as_object_mut().and_then(|p| p.remove(name)).is_none() {
        let names: Vec<String> = peers().into_iter().map(|(n, _)| n).collect();
        return Err(format!("no paired machine {name}; paired: {}", if names.is_empty() { "none".into() } else { names.join(", ") }));
    }
    config::save_config(&config_path(), &v)?;
    println!("removed {name}: it can't use this machine any more, nor this machine it");
    Ok(())
}

// ---- the client side: the model's `peer` tool ----

pub fn def() -> Value {
    json!({
        "name": "peer",
        "description": format!("Use another machine paired with atom (any OS); paired: {}. run {{peer, tool, input}} runs one of your tools there (bash, read, write, edit, grep, glob, python, …) with the same input as here. ask {{peer, text}} messages the model on that machine: it works there and replies, and the conversation continues across asks. info {{peer}}: its OS, folder, shell and model.", reachable().join(", ")),
        "input_schema": {"type": "object", "properties": {
            "action": {"type": "string", "enum": ["run", "ask", "info"]},
            "peer": {"type": "string"}, "tool": {"type": "string"}, "input": {"type": "object"}, "text": {"type": "string"}
        }, "required": ["action", "peer"]},
    })
}

pub fn needs_ok(i: &Value) -> bool {
    i["action"] != "info"
}

pub fn summary(i: &Value) -> String {
    let what = match i["action"].as_str().unwrap_or("") {
        "run" => format!("{} {}", i["tool"].as_str().unwrap_or(""), tools::summary(i["tool"].as_str().unwrap_or(""), &i["input"])),
        "ask" => i["text"].as_str().unwrap_or("").lines().next().unwrap_or("").to_string(),
        a => a.to_string(),
    };
    let full = format!("{} {what}", i["peer"].as_str().unwrap_or(""));
    let mut s: String = full.chars().take(140).collect();
    if s.len() < full.len() {
        // Shown for approval: say that there is more.
        s.push_str(" …");
    }
    s
}

pub fn call(i: &Value, cancel: &AtomicBool) -> Res<String> {
    let name = i["peer"].as_str().unwrap_or("");
    let p = peers().into_iter().find(|(n, p)| n == name && p["url"].is_string()).map(|(_, p)| p).ok_or_else(|| format!("no paired machine {name}; paired: {}", reachable().join(", ")))?;
    let (url, secret) = (p["url"].as_str().unwrap_or(""), p["secret"].as_str().and_then(unhex).ok_or("bad secret in config")?);
    let (path, body) = match i["action"].as_str().unwrap_or("") {
        "run" => ("/run", json!({"tool": i["tool"], "input": i["input"]})),
        "ask" => ("/ask", json!({"text": i["text"]})),
        "info" => ("/info", json!({})),
        a => return Err(format!("unknown action `{a}`")),
    };
    let body = body.to_string();
    let (me, time, nonce) = (host_name(), config::now_ms().to_string(), new_nonce());
    let (req, body, sig) = signed(url, path, &me, &secret, &body, &time, &nonce)?;
    // In a thread, so an interrupt returns at once.
    let (tx, rx) = std::sync::mpsc::channel();
    thread::spawn(move || {
        let _ = tx.send(answer(req.send_bytes(&body), &secret, &sig));
    });
    let r = loop {
        match rx.recv_timeout(Duration::from_millis(50)) {
            Ok(r) => break r,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) if cancel.load(std::sync::atomic::Ordering::Relaxed) => return Err("interrupted".into()),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(_) => return Err("request failed".into()),
        }
    };
    let v: Value = match r {
        Ok(v) => v,
        Err((0, e)) => return Err(format!("{name} unreachable ({url}): {e}")),
        Err((c, e)) => return Err(format!("{name} refused ({c}): {e}")),
    };
    if path == "/info" {
        return Ok(v.to_string());
    }
    let out = v["out"].as_str().unwrap_or("").to_string();
    if v["ok"] == true { Ok(out) } else { Err(out) }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn post(url: &str, path: &str, peer: &str, secret: &[u8], body: &str, time: u64) -> Result<Value, (u16, String)> {
        post_with_nonce(url, path, peer, secret, body, time, "n")
    }

    fn post_with_nonce(url: &str, path: &str, peer: &str, secret: &[u8], body: &str, time: u64, nonce: &str) -> Result<Value, (u16, String)> {
        let (req, body, sig) = signed(url, path, peer, secret, body, &time.to_string(), nonce).unwrap();
        answer(req.send_bytes(&body), secret, &sig)
    }

    /// A signed request in the clear, as atom sent them before 0.3.12.
    fn post_clear(url: &str, path: &str, peer: &str, secret: &[u8], body: &str, time: u64) -> (u16, String) {
        let time = time.to_string();
        let sig = hex(&mac(secret, &[peer.as_bytes(), path.as_bytes(), time.as_bytes(), b"clear", body.as_bytes()]));
        let r = crate::api::shared_http().post(&format!("{url}{path}")).set("x-atom-peer", peer).set("x-atom-time", &time).set("x-atom-nonce", "clear").set("x-atom-sig", &sig).send_string(body);
        match r {
            Ok(r) => (r.status(), r.into_string().unwrap()),
            Err(crate::http::Error::Status(c, r)) => (c, r.into_string().unwrap()),
            Err(e) => panic!("{e}"),
        }
    }

    /// The app and atom each have this code; both must make the same bytes.
    #[test]
    fn sealed_as_on_the_other_side() {
        let secret = [7u8; 32];
        let sealed = seal(&request_key(&secret, "1", "ab"), "/info", b"{}".to_vec()).unwrap();
        assert_eq!(hex(&sealed), "fd38172c0b94e11451cd3bb8763afe714155");
        let sealed = seal(&reply_key(&secret, "cd"), "200", b"{}".to_vec()).unwrap();
        assert_eq!(hex(&sealed), "3866d59622c7faf56948f73674cd6b2bc502");
        assert_eq!(open(&reply_key(&secret, "cd"), "200", sealed.clone()).unwrap(), b"{}");
        assert!(open(&reply_key(&secret, "cd"), "400", sealed.clone()).is_none());
        assert!(open(&reply_key(&secret, "ce"), "200", sealed).is_none());
    }

    #[test]
    fn using_a_machine_lets_nothing_in() {
        assert_eq!(accepted(&json!({"secret": "aa"})), Some("aa"));
        assert_eq!(accepted(&json!({"url": "http://x", "secret": "aa"})), None);
        assert_eq!(accepted(&json!({"url": "http://x", "secret": "aa", "accept": "bb"})), Some("bb"));
    }

    #[test]
    fn codes_resist_offline_guessing() {
        let c = new_code().unwrap();
        assert_eq!(c.len(), 12);
        assert_ne!(c, new_code().unwrap());
    }

    #[test]
    fn trickled_requests_end_at_the_deadline() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut c = TcpStream::connect(l.local_addr().unwrap()).unwrap();
        let (s, _) = l.accept().unwrap();
        thread::spawn(move || while c.write_all(b"x").is_ok() { thread::sleep(Duration::from_millis(10)) });
        let start = Instant::now();
        let mut r = BufReader::new(Timed { s, until: start + Duration::from_millis(200) });
        assert!(read_bounded_line(&mut r, MAX_HEADER_LINE).is_err());
        assert!(start.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn pair_then_use_the_other_machine() {
        let dir = std::env::temp_dir().join(format!("atom-cluster-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("hello.txt"), "from afar\n").unwrap();
        *DIR.lock().unwrap() = Some(dir.clone());
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let srv = Arc::new(Server {
            started: config::now_ms(),
            code: Mutex::new(Some(("rightcode".into(), Instant::now(), 0))),
            seen: Mutex::default(),
            agents: Mutex::default(),
            ctxs: Mutex::default(),
            cfg: None,
            cwd: dir.clone(),
            read_only: false,
        });
        thread::spawn(move || accept(listener, srv));

        // A wrong code is refused and nothing is stored.
        assert_eq!(pair(&addr, "wrongcode").unwrap_err(), "wrong pairing code");
        assert!(peers().is_empty());
        pair(&addr, "rightcode").unwrap();
        // The code works once.
        assert!(pair(&addr, "rightcode").unwrap_err().contains("no pairing code"));
        // Both sides hold the same secret (here in one config, as both run in one process).
        let me = host_name();
        assert_eq!(reachable(), vec![me.clone()]);

        let peer = |i: Value| call(&i, &AtomicBool::new(false));
        let out = peer(json!({"action": "run", "peer": me, "tool": "read", "input": {"path": "hello.txt"}})).unwrap();
        assert!(out.contains("from afar"), "{out}");
        // Persistent per-peer Ctx: second read of unchanged file deduplicates!
        let out2 = peer(json!({"action": "run", "peer": me, "tool": "read", "input": {"path": "hello.txt"}})).unwrap();
        assert!(out2.starts_with("(unchanged"), "{out2}");
        assert!(peer(json!({"action": "info", "peer": me})).unwrap().contains(std::env::consts::OS));
        assert!(peer(json!({"action": "run", "peer": me, "tool": "peer", "input": {}})).unwrap_err().contains("don't chain"));
        // The model on the other side needs a login there.
        assert!(peer(json!({"action": "ask", "peer": me, "text": "hi"})).unwrap_err().contains("atom login"));

        let url = format!("http://{addr}");
        let secret = unhex(peers()[0].1["secret"].as_str().unwrap()).unwrap();
        let now = config::now_ms();
        assert!(post(&url, "/info", &me, &secret, "{}", now).is_ok());
        assert_eq!(post(&url, "/info", &me, &secret, "{}", now).unwrap_err(), (401, "replayed request".into()));
        assert_eq!(post(&url, "/info", &me, b"guess", "{}", now + 1).unwrap_err(), (401, "bad signature".into()));
        assert!(post(&url, "/info", &me, &secret, "{}", now - 120_000).unwrap_err().1.contains("too old"));
        // From before this server started: an earlier one may have answered it already.
        assert!(post(&url, "/info", &me, &secret, "{}", now - 30_000).unwrap_err().1.contains("too old"));
        // In the clear only for the desktop app of this computer.
        assert_eq!(post_clear(&url, "/info", &me, &secret, "{}", now).0, 426);
        LOCAL_PEERS.lock().unwrap().push(("local-app".into(), vec![9; 32]));
        let (code, text) = post_clear(&url, "/info", "local-app", &[9; 32], "{}", now);
        assert!(code == 200 && text.contains(std::env::consts::OS), "{code} {text}");
        assert_eq!(post(&url, "/info", "stranger", &secret, "{}", now + 2).unwrap_err().1, "unknown peer; pair first");
        // The same tag in upper-case hex is the same request.
        let upper = |sig: String, t: u64| {
            let r = crate::api::shared_http().post(&format!("{url}/info")).set("x-atom-peer", &me).set("x-atom-time", &t.to_string()).set("x-atom-nonce", "clear").set("x-atom-sig", &sig).send_string("{}");
            matches!(r, Err(crate::http::Error::Status(401, _)))
        };
        let sig = hex(&mac(&secret, &[me.as_bytes(), b"/info", now.to_string().as_bytes(), b"clear", b"{}"]));
        assert!(upper(sig.to_uppercase(), now));
        // Same-millisecond parallel requests with distinct nonces all succeed; reusing a nonce is still rejected.
        let ts = now + 5;
        let handles: Vec<_> = (0..6)
            .map(|k| {
                let (u, m, s) = (url.clone(), me.clone(), secret.clone());
                thread::spawn(move || post_with_nonce(&u, "/info", &m, &s, "{}", ts, &format!("nonce-{k}")))
            })
            .collect();
        for h in handles {
            assert!(h.join().unwrap().is_ok());
        }
        assert_eq!(post_with_nonce(&url, "/info", &me, &secret, "{}", ts, "nonce-0").unwrap_err(), (401, "replayed request".into()));
        // Oversized unauthenticated request is rejected with 401 before allocating body.
        {
            let mut s = TcpStream::connect(&addr).unwrap();
            s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let _ = write!(s, "POST /info HTTP/1.1\r\nHost: x\r\nContent-Length: 999999999\r\n\r\n");
            let mut resp = String::new();
            let _ = s.read_to_string(&mut resp);
            assert!(resp.starts_with("HTTP/1.1 401"), "{resp}");
        }
        // A signature covers the body: changing it breaks the signature.
        let time = (now + 3).to_string();
        let sig = hex(&mac(&secret, &[me.as_bytes(), b"/run", time.as_bytes(), b"n", b"{}"]));
        let r = crate::api::shared_http().post(&format!("{url}/run")).set("x-atom-peer", &me).set("x-atom-time", &time).set("x-atom-nonce", "n").set("x-atom-sig", &sig).send_string(r#"{"tool":"bash","input":{"command":"echo hi"}}"#);
        assert!(matches!(r, Err(crate::http::Error::Status(401, _))));

        // Read-only: the same peer may look at this folder and do nothing else.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let ro = format!("http://{}", listener.local_addr().unwrap());
        let srv = Arc::new(Server {
            started: now,
            code: Mutex::new(None),
            seen: Mutex::default(),
            agents: Mutex::default(),
            ctxs: Mutex::default(),
            cfg: None,
            cwd: dir.clone(),
            read_only: true,
        });
        thread::spawn(move || accept(listener, srv));
        let run = |tool: &str, input: Value| post_with_nonce(&ro, "/run", &me, &secret, &json!({"tool": tool, "input": input}).to_string(), now, &format!("{tool} {input}")).unwrap();
        assert!(run("read", json!({"path": "hello.txt"}))["out"].as_str().unwrap().contains("from afar"));
        for (tool, input) in [
            ("read", json!({"path": "../x"})),
            ("read", json!({"path": config::scratch_root()})),
            ("read", json!({"path": ".env"})),
            ("bash", json!({"command": "echo hi"})),
            ("write", json!({"path": "a", "content": "b"})),
            ("python", json!({"code": "1"})),
        ] {
            assert!(run(tool, input)["out"].as_str().unwrap().contains("not allowed"), "{tool}");
        }
        for path in ["/ask", "/app/info"] {
            assert!(post(&ro, path, &me, &secret, r#"{"text":"hi"}"#, now).unwrap_err().1.contains("only shares its files"));
        }

        // Unpaired: refused at once, by a server that is already running too.
        assert!(unpair("nobody").unwrap_err().contains(&me));
        unpair(&me).unwrap();
        assert_eq!(post(&url, "/info", &me, &secret, "{}", now + 6).unwrap_err().1, "unknown peer; pair first");
        *DIR.lock().unwrap() = None;
        let _ = fs::remove_dir_all(&dir);
    }
}
