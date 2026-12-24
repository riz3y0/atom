//! A command's life beside atom's: its output goes into its log, and when atom exits it either
//! goes on alone or ends with everything it started.

use super::{Res, detach};
use std::fs::File;
use std::io::{PipeReader, Read as _, Write as _};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::thread::{self, JoinHandle};
use std::time::Duration;

/// The thread that copies a command's output from its pipe into its log.
pub(super) struct Logger {
    thread: JoinHandle<Option<PipeReader>>,
    let_go: Arc<AtomicBool>,
}

impl Logger {
    /// Counts what it wrote in `len` and sets `done` once the pipe is closed.
    pub(super) fn start(mut pipe: PipeReader, mut log: File, len: Arc<AtomicU64>, done: Arc<AtomicBool>) -> Self {
        let let_go = Arc::new(AtomicBool::new(false));
        let asked = let_go.clone();
        let thread = thread::spawn(move || {
            let mut buf = [0u8; 16 << 10];
            while output_or(&pipe, &asked) {
                match pipe.read(&mut buf) {
                    Ok(n) if n > 0 && log.write_all(&buf[..n]).is_ok() => len.fetch_add(n as u64, Relaxed),
                    Err(_) if asked.load(Relaxed) => break,
                    _ => {
                        done.store(true, Relaxed);
                        return None;
                    }
                };
            }
            Some(pipe)
        });
        Logger { thread, let_go }
    }

    /// The thread is to stop soon. With several commands to hand over, ask all of them first.
    pub(super) fn let_go(&self) {
        self.let_go.store(true, Relaxed);
    }

    /// Hands the pipe to a process of its own, so that the command can go on filling its log
    /// once atom is gone. Nothing is lost on the way: what this thread didn't read stays in the pipe.
    pub(super) fn outlive_atom(self, log: &Path) -> Res<()> {
        self.let_go();
        #[cfg(windows)]
        while !self.thread.is_finished() {
            use std::os::windows::io::AsRawHandle as _;
            // It sits in a read that only ends with more output.
            // SAFETY: the handle belongs to a thread that isn't joined yet.
            unsafe { super::win32::CancelSynchronousIo(self.thread.as_raw_handle() as _) };
            thread::sleep(Duration::from_millis(5));
        }
        // None: the command closed its output already.
        let Some(pipe) = self.thread.join().ok().flatten() else { return Ok(()) };
        let log = File::options().create(true).append(true).open(log).map_err(|e| e.to_string())?;
        let mut copy = if cfg!(windows) {
            let mut c = Command::new(std::env::current_exe().map_err(|e| e.to_string())?);
            c.arg(COPY);
            c
        } else {
            Command::new("cat")
        };
        detach(&mut copy);
        copy.stdin(pipe).stdout(log).stderr(Stdio::null()).spawn().map(drop).map_err(|e| e.to_string())
    }
}

/// `atom __copy` stands in for `cat` on Windows.
pub const COPY: &str = "__copy";

pub fn copy_stdin() {
    let (mut from, mut to, mut buf) = (std::io::stdin().lock(), std::io::stdout().lock(), [0u8; 16 << 10]);
    while let Ok(n @ 1..) = from.read(&mut buf) {
        if to.write_all(&buf[..n]).and_then(|_| to.flush()).is_err() {
            break;
        }
    }
}

/// Waits for output (or the end of it); false once `let_go` is set.
#[cfg(unix)]
fn output_or(pipe: &PipeReader, let_go: &AtomicBool) -> bool {
    use std::os::fd::AsRawFd as _;
    let mut fd = libc::pollfd { fd: pipe.as_raw_fd(), events: libc::POLLIN, revents: 0 };
    while !let_go.load(Relaxed) {
        // SAFETY: one valid entry, whose descriptor stays open as long as `pipe`.
        match unsafe { libc::poll(&mut fd, 1, 100) } {
            0 => {}
            -1 if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted => {}
            _ => return true,
        }
    }
    false
}

#[cfg(not(unix))]
fn output_or(_: &PipeReader, let_go: &AtomicBool) -> bool {
    !let_go.load(Relaxed)
}

/// Ends `roots` and everything they started, wherever it moved to. They are asked first; what is
/// still there after a moment is killed.
#[cfg(unix)]
pub(super) fn stop(roots: &[u32]) {
    const GRACE: Duration = Duration::from_secs(3);
    if roots.is_empty() {
        return;
    }
    let mut family = roots.iter().map(|p| *p as i32).collect();
    // Whoever joins later isn't asked: a command cleaning up after itself may need others for that.
    signal(&members(&mut family), libc::SIGTERM);
    let start = std::time::Instant::now();
    // Past twice the time, only something the kernel won't let go of is left.
    while start.elapsed() < GRACE * 2 {
        let alive = members(&mut family);
        if alive.is_empty() {
            return;
        }
        if start.elapsed() > GRACE {
            signal(&alive, libc::SIGKILL);
        }
        thread::sleep(Duration::from_millis(20));
    }
}

#[cfg(not(unix))]
pub(super) fn stop(roots: &[u32]) {
    roots.iter().for_each(|p| super::kill_tree(*p));
}

/// `root`, then everything it started.
pub(super) fn family(root: u32) -> Vec<u32> {
    #[cfg(unix)]
    let started = members(&mut [root as i32].into()).into_iter().map(|p| p as u32).filter(|p| *p != root);
    #[cfg(not(unix))]
    let started = [];
    std::iter::once(root).chain(started).collect()
}

/// Adds to `family` all that its members started, and returns the ones still alive. A child that
/// lost its parent is known by its group or session, one that left those by its parent.
#[cfg(unix)]
fn members(family: &mut std::collections::HashSet<i32>) -> Vec<i32> {
    let all = processes();
    // An id nobody carries any more is free: who gets it next isn't family.
    family.retain(|id| all.iter().any(|p| p.contains(id)));
    loop {
        let before = family.len();
        family.extend(all.iter().filter(|p| p.iter().any(|id| family.contains(id))).map(|p| p[0]).collect::<Vec<_>>());
        if family.len() == before {
            return all.iter().map(|p| p[0]).filter(|p| family.contains(p)).collect();
        }
    }
}

/// Every running process: its id, parent, group and session. Zombies are over.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn processes() -> Vec<[i32; 4]> {
    let ids = |pid: &str| {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        // The name in brackets can hold anything.
        let mut fields = stat[stat.rfind(')')? + 1..].split_whitespace();
        fields.next().filter(|state| !matches!(*state, "Z" | "X"))?;
        let mut id = || fields.next()?.parse().ok();
        Some([pid.parse().ok()?, id()?, id()?, id()?])
    };
    let dir = std::fs::read_dir("/proc").into_iter().flatten().flatten();
    dir.filter_map(|e| ids(e.file_name().to_str().filter(|n| n.starts_with(|c: char| c.is_ascii_digit()))?)).collect()
}

#[cfg(all(unix, not(any(target_os = "linux", target_os = "android"))))]
fn processes() -> Vec<[i32; 4]> {
    // One `-o` each: FreeBSD takes all that follows the first `=` as the header.
    let Ok(out) = Command::new("ps").args(["-A", "-o", "pid=", "-o", "ppid=", "-o", "pgid=", "-o", "stat="]).stdin(Stdio::null()).stderr(Stdio::null()).output() else {
        return vec![];
    };
    let ids = |line: &str| {
        let mut fields = line.split_whitespace();
        let mut id = || fields.next()?.parse::<i32>().ok();
        let (pid, parent, group) = (id()?, id()?, id()?);
        fields.next().filter(|state| !state.starts_with('Z'))?;
        // SAFETY: only asks; -1 for a process that is gone.
        Some([pid, parent, group, unsafe { libc::getsid(pid) }])
    };
    String::from_utf8_lossy(&out.stdout).lines().filter_map(ids).collect()
}

#[cfg(unix)]
fn signal(pids: &[i32], sig: i32) {
    let mut root = vec![];
    for pid in pids {
        // SAFETY: sends a signal to one process.
        if unsafe { libc::kill(*pid, sig) } != 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM) {
            root.push(pid.to_string());
        }
    }
    if !root.is_empty() {
        // Started by `elevate`. Its grant lasts until atom is gone.
        let kill = ["-n", "kill", "-s", if sig == libc::SIGKILL { "KILL" } else { "TERM" }, "--"];
        let _ = Command::new("sudo").args(kill).args(root).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status();
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::time::Instant;

    fn within(limit: Duration, mut ok: impl FnMut() -> bool) -> bool {
        let start = Instant::now();
        while start.elapsed() < limit {
            if ok() {
                return true;
            }
            thread::sleep(Duration::from_millis(20));
        }
        ok()
    }

    fn sh(script: &str) -> Command {
        let mut c = Command::new("bash");
        c.args(["-c", script]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
        detach(&mut c);
        c
    }

    #[test]
    fn a_command_goes_on_logging_without_its_logger() {
        let log = std::env::temp_dir().join(format!("atom-outlive-{}.log", std::process::id()));
        let (r, w) = std::io::pipe().unwrap();
        let mut child = sh("for i in $(seq 60); do echo $i; sleep 0.01; done").stdout(w).spawn().unwrap();
        let (len, done) = (Arc::new(AtomicU64::new(0)), Arc::new(AtomicBool::new(false)));
        let logger = Logger::start(r, File::create(&log).unwrap(), len.clone(), done);
        assert!(within(Duration::from_secs(10), || len.load(Relaxed) > 0));
        logger.outlive_atom(&log).unwrap();
        let written = len.load(Relaxed);
        assert!(child.wait().unwrap().success(), "its pipe broke");
        let all: String = (1..=60).map(|i| format!("{i}\n")).collect();
        assert!(within(Duration::from_secs(10), || std::fs::read_to_string(&log).unwrap() == all), "lost or mixed up lines");
        assert!(written < all.len() as u64 && len.load(Relaxed) == written, "this process still logged");
        let _ = std::fs::remove_file(&log);
    }

    #[test]
    fn stopping_reaches_what_moved_away_and_what_ignores_it() {
        // One child in a session of its own (a group where there is no `setsid`: FreeBSD, macOS), one
        // that ignores being asked, and one whose parent is gone. macOS's bash 3.2 has no $BASHPID.
        let pids = std::env::temp_dir().join(format!("atom-stop-{}.pids", std::process::id()));
        let script = format!(
            "if command -v setsid; then setsid sleep 300 & else set -m; sleep 300 & set +m; fi; echo $! >> {p}; (trap '' TERM; sh -c 'echo $PPID' >> {p}; while :; do sleep 1; done) & (sleep 300 & echo $! >> {p}); wait",
            p = pids.display()
        );
        let mut child = sh(&script).spawn().unwrap();
        let read = || std::fs::read_to_string(&pids).unwrap_or_default().lines().filter_map(|l| l.parse::<i32>().ok()).collect::<Vec<_>>();
        assert!(within(Duration::from_secs(10), || read().len() == 3));
        let mut started = read();
        started.push(child.id() as i32);
        let running = |pid: &i32| processes().iter().any(|p| p[0] == *pid);
        assert!(started.iter().all(running), "{started:?}");
        stop(&[child.id()]);
        assert!(!started.iter().any(running), "{started:?}");
        let _ = child.wait();
        let _ = std::fs::remove_file(&pids);
    }
}
