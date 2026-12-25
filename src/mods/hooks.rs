//! Shell commands that mods run by themselves: hooks and status lines. Each gets the event
//! as JSON on stdin and the usual parts of it in `ATOM_*` variables.
use super::{Hook, Status, session};
use crate::{Res, tools};
use serde_json::{Value, json};
use std::{
    io::{Read, Write},
    path::Path,
    process::{Command, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering::Relaxed},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

/// How much of a command's output counts.
const OUTPUT: usize = 16 * 1024;
/// Longest value handed over in a variable; systems refuse to start a program with more.
const VARIABLE: usize = if cfg!(windows) { 16 * 1024 } else { 100 * 1024 };

/// Reads all of a pipe, so that the command never waits for it, and keeps the start.
fn drain(mut pipe: impl Read + Send + 'static) -> mpsc::Receiver<String> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut kept = vec![];
        let mut buf = [0; 4096];
        while let Ok(n @ 1..) = pipe.read(&mut buf) {
            let room = OUTPUT.saturating_sub(kept.len()).min(n);
            kept.extend_from_slice(&buf[..room]);
        }
        let _ = tx.send(String::from_utf8_lossy(&kept).trim().to_string());
    });
    rx
}

/// Runs a command to its end; its output, or why it failed.
fn run(script: &str, event: &Value, cwd: &Path, timeout: u64, cancel: &AtomicBool) -> Res<String> {
    let (program, args, _) = tools::shell();
    let mut cmd = Command::new(program);
    cmd.args(args).arg(script).current_dir(cwd).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    for (var, value) in [
        ("ATOM_EVENT", &event["event"]),
        ("ATOM_MOD", &event["mod"]),
        ("ATOM_TOOL", &event["tool"]),
        ("ATOM_PATH", &event["input"]["path"]),
        ("ATOM_COMMAND", &event["input"]["command"]),
        ("ATOM_OK", &event["ok"]),
        ("ATOM_MESSAGE", &event["message"]),
    ] {
        let value = match value {
            Value::Null => String::new(),
            Value::String(s) => s.clone(),
            v => v.to_string(),
        };
        if value.len() > VARIABLE || value.contains('\0') {
            return Err(format!("{var} is too long or not text"));
        }
        cmd.env(var, value);
    }
    tools::detach(&mut cmd);
    let mut child = cmd.spawn().map_err(|e| format!("couldn't start: {e}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        let text = event.to_string();
        // A command that doesn't read it must not hold atom up.
        thread::spawn(move || stdin.write_all(text.as_bytes()));
    }
    let outputs = [child.stdout.take().map(drain), child.stderr.take().map(drain)];
    let end = Instant::now() + Duration::from_secs(timeout);
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break Ok(s),
            Err(e) => break Err(e.to_string()),
            Ok(None) if cancel.load(Relaxed) => break Err("cancelled".into()),
            Ok(None) if Instant::now() >= end => break Err(format!("no end after {timeout} seconds")),
            Ok(None) => thread::sleep(Duration::from_millis(5)),
        }
    };
    if status.is_err() {
        tools::kill_tree(child.id());
        let _ = child.kill();
        let _ = child.wait();
    }
    let status = status?;
    // A program it left in the background may keep the pipe open.
    let said: Vec<String> = outputs.into_iter().flatten().filter_map(|rx| rx.recv_timeout(Duration::from_millis(500)).ok()).filter(|s| !s.is_empty()).collect();
    let said = said.join("\n");
    match status.success() {
        true => Ok(said),
        false if said.is_empty() => Err(status.to_string()),
        false => Err(said),
    }
}

/// Runs the `tool_start` hooks. Some(why) when one of them stops the tool.
pub fn before_tool(name: &str, input: &Value, cwd: &Path, cancel: &AtomicBool) -> Option<String> {
    let mods = session();
    for h in mods.hooks.get("tool_start")?.iter().filter(|h| h.wants(name)) {
        let Some(script) = &h.run else { continue };
        let event = json!({"event": "tool_start", "mod": h.id, "cwd": cwd, "tool": name, "input": input});
        if let (Err(e), true) = (run(script, &event, cwd, h.timeout, cancel), h.block) {
            return Some(format!("blocked by the mod {}: {e}", h.id));
        }
    }
    None
}

/// Runs the `tool_end` hooks and adds what they have to say to the tool's output.
pub fn after_tool(name: &str, input: &Value, ok: bool, out: &mut String, cwd: &Path, cancel: &AtomicBool) {
    let mods = session();
    for h in mods.hooks.get("tool_end").into_iter().flatten().filter(|h| h.wants(name)) {
        let Some(script) = &h.run else { continue };
        let start: String = out.chars().take(OUTPUT).collect();
        let event = json!({"event": "tool_end", "mod": h.id, "cwd": cwd, "tool": name, "input": input, "ok": ok, "output": start});
        let said = run(script, &event, cwd, h.timeout, cancel).unwrap_or_else(|e| e);
        // An image or a PDF is data, not text to add to.
        if h.feedback && !said.is_empty() && !out.starts_with(crate::media::MARK) {
            *out += &format!("\n[mod {}]\n{said}", h.id);
        }
    }
}

/// Runs a hook's command off this thread. `show` gets the line to display and whether it failed.
pub fn in_background(h: &Hook, event: &str, message: &str, show: impl Fn(String, bool) + Send + 'static) {
    let Some(script) = h.run.clone() else { return };
    let (h, cwd) = (h.clone(), std::env::current_dir().unwrap_or_default());
    let message: String = message.chars().take(4000).filter(|c| *c != '\0').collect();
    let event = json!({"event": event, "mod": h.id, "cwd": cwd, "message": message});
    thread::spawn(move || match run(&script, &event, &cwd, h.timeout, &AtomicBool::new(false)) {
        Ok(out) if h.show => show(out.lines().next().unwrap_or("").into(), false),
        Ok(_) => {}
        Err(e) => show(format!("{} · {}", h.id, e.lines().next().unwrap_or("")), true),
    });
}

/// Keeps a status line current until mods are loaded again or `show` returns false.
pub fn watch(id: &str, status: &Status, show: impl Fn(String) -> bool + Send + 'static) {
    let (status, generation) = (status.clone(), session().generation);
    let id = id.to_string();
    thread::spawn(move || {
        let cwd = std::env::current_dir().unwrap_or_default();
        let event = json!({"event": "status", "mod": id, "cwd": cwd});
        while session().generation == generation {
            let out = run(&status.run, &event, &cwd, status.every.max(10), &AtomicBool::new(false)).unwrap_or_default();
            if session().generation != generation || !show(out.lines().next().unwrap_or("").into()) {
                return;
            }
            thread::sleep(Duration::from_secs(status.every));
        }
    });
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn sh(script: &str, timeout: u64) -> Res<String> {
        let event = json!({"event": "tool_start", "tool": "bash", "input": {"command": "git push --force"}});
        run(script, &event, Path::new("/"), timeout, &AtomicBool::new(false))
    }

    #[test]
    fn commands_get_the_event_and_say_how_it_went() {
        assert_eq!(sh("echo \"$ATOM_TOOL: $ATOM_COMMAND\"", 5).unwrap(), "bash: git push --force");
        assert!(sh("cat", 5).unwrap().contains("\"input\":{\"command\":\"git push --force\"}"));
        assert_eq!(sh("echo no >&2; exit 2", 5).unwrap_err(), "no");
        assert!(sh("exit 3", 5).unwrap_err().contains('3'));
        assert!(sh("sleep 20", 1).unwrap_err().contains("1 seconds"));
        assert_eq!(sh("yes | head -c 200000", 5).unwrap().len(), OUTPUT - 1);
    }
}
