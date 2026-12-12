//! Prompt enhancer (optional): rewrite a rough prompt into a task atom can
//! finish in one go. The rewrite replaces the draft for review; nothing is
//! sent until the user presses Enter, and the original is one key away.
use super::*;

const SYSTEM: &str = "You rewrite a developer's request for atom, a coding agent in their terminal, so it can finish the work in one go. atom reads, searches and edits files, runs commands and tests, navigates code through language servers, runs independent tool calls in parallel, tracks multi-step work in a todo list, can hand broad research to subagents or split independent parts across a team of agents, and checks its work before reporting.

Write the request the developer would have written with five more minutes:
- Keep their intent, scope and decisions. Never add features, refactors, tests or polish they didn't ask for. Where something is ambiguous, state the most reasonable assumption in one line instead of asking.
- Name concrete targets when the context shows them: files and directories (paths in backticks), symbols, commands, error messages. Don't invent paths.
- Say what done looks like: the observable result, and how to verify it with this project's own build, test or check command when the context shows one.
- For work with several parts, list the parts as short numbered steps and say which are independent, so they can run in parallel or go to subagents.
- Mention constraints that matter: what not to touch, compatibility, style to match.
- Size it to the task: a small fix stays one to three sentences. Don't pad.
Reply with only the rewritten request, in the developer's language and voice (first person, imperative). No preamble, headings, quotes or commentary.";

/// The request to rewrite, with what the enhancer should know: the project
/// and the last few messages, so \"fix that\" can be resolved.
fn request(draft: &str, items: &[Item], branch: Option<&str>) -> String {
    let cwd = std::env::current_dir().unwrap_or_default();
    let mut entries: Vec<String> = std::fs::read_dir(&cwd)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            let dir = e.file_type().is_ok_and(|t| t.is_dir());
            (!name.starts_with('.') || name == ".github").then(|| if dir { format!("{name}/") } else { name })
        })
        .collect();
    entries.sort();
    entries.truncate(60);
    let mut out = format!("# Project\n{}", cwd.display());
    if let Some(b) = branch {
        out += &format!(" (git branch {b})");
    }
    out += &format!("\nTop level: {}", entries.join("  "));
    out += &crate::tools::patterns(&cwd);
    let recent: Vec<String> = items
        .iter()
        .rev()
        .filter_map(|it| match &it.kind {
            Kind::User(t) => Some(format!("Developer: {}", clip_chars(t, 600))),
            Kind::Text(t) if !t.trim().is_empty() => Some(format!("atom: {}", clip_chars(t, 600))),
            _ => None,
        })
        .take(4)
        .collect();
    if !recent.is_empty() {
        out += "\n\n# Conversation so far (latest last)\n";
        out += &recent.into_iter().rev().collect::<Vec<_>>().join("\n\n");
    }
    out + &format!("\n\n# Request to rewrite\n{draft}")
}

fn clip_chars(s: &str, n: usize) -> String {
    let t = s.trim();
    match t.char_indices().nth(n) {
        Some((at, _)) => format!("{}…", &t[..at]),
        None => t.to_string(),
    }
}

/// The model's rewrite, without a code fence or quotes it may have wrapped it in.
fn tidy(reply: &str) -> String {
    let mut t = reply.trim();
    if t.starts_with("```") && t.ends_with("```") && t.len() > 6 {
        t = t[3..t.len() - 3].trim_start_matches(|c: char| c.is_ascii_alphanumeric()).trim();
    }
    if t.len() > 1 && t.starts_with('"') && t.ends_with('"') {
        t = t[1..t.len() - 1].trim();
    }
    t.to_string()
}

fn rewrite(mut cfg: Config, user: String, cancel: &Arc<AtomicBool>) -> Res<String> {
    cfg.keepalive_min = 0;
    cfg.effort = None;
    let mut api = crate::api::Api::new(cfg);
    let mut msgs = vec![serde_json::json!({"role": "user", "content": [{"type": "text", "text": user}]})];
    let r = api.send(SYSTEM, &serde_json::json!([]), &mut msgs, cancel, &mut |_| {})?;
    let text: String = r.content.iter().filter(|b| b["type"] == "text").filter_map(|b| b["text"].as_str()).collect();
    match tidy(&text) {
        t if t.is_empty() => Err("the model returned nothing".into()),
        t => Ok(t),
    }
}

impl Ui {
    /// Ctrl+G: enhance the draft; again while it runs cancels; again on an
    /// untouched rewrite restores the original.
    pub(super) fn enhance_key(&mut self) {
        if let Some((_, cancel)) = self.enhancing.take() {
            cancel.store(true, Relaxed);
            return self.show_toast("prompt enhancement cancelled", false);
        }
        let draft: String = self.input.iter().collect();
        if let Some((original, _)) = self.enhanced.take().filter(|(_, rewrite)| *rewrite == draft) {
            self.set_input(&original);
            return self.show_toast("restored your prompt", false);
        }
        self.enhance(draft);
    }

    pub(super) fn enhance(&mut self, draft: String) {
        if draft.trim().is_empty() || draft.starts_with('/') || draft.starts_with('!') {
            return self.show_toast("type a prompt first, then ctrl+g to enhance it", true);
        }
        let (Some(cfg), Some(tx)) = (self.live.clone().or_else(|| self.cfg.clone()), self.tx.clone()) else {
            return self.show_toast("no model to enhance with yet", true);
        };
        let cancel = Arc::new(AtomicBool::new(false));
        let user = request(&draft, &self.items, self.git_branch.as_deref());
        self.enhancing = Some((draft.clone(), cancel.clone()));
        thread::spawn(move || {
            let res = rewrite(cfg, user, &cancel);
            if !cancel.load(Relaxed) {
                let _ = tx.send(Msg::Enhanced(draft, res));
            }
        });
    }

    /// The rewrite replaces the draft only if the user hasn't changed it meanwhile.
    pub(super) fn enhanced(&mut self, draft: String, res: Res<String>) {
        if self.enhancing.as_ref().is_none_or(|(d, _)| *d != draft) {
            return;
        }
        self.enhancing = None;
        let now: String = self.input.iter().collect();
        match res {
            Err(e) => self.show_toast(format!("couldn't enhance the prompt: {}", clip_chars(&e, 120)), true),
            Ok(_) if now != draft => self.show_toast("you changed the prompt meanwhile, so the rewrite was dropped", true),
            Ok(t) => {
                self.set_input(&t);
                self.enhanced = Some((draft, t));
                self.show_toast("prompt enhanced · review, then Enter · ctrl+g restores yours", false);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::tests::test_ui;

    #[test]
    fn request_carries_project_and_recent_conversation() {
        let items = vec![
            Item::new(Kind::User("why does parse fail on tabs?".into())),
            Item::new(Kind::Text("The lexer skips only spaces in `src/lexer.rs`.".into())),
        ];
        let r = request("fix that", &items, Some("main"));
        assert!(r.contains("(git branch main)") && r.contains("Top level:"), "{r}");
        let convo = r.find("Developer: why does parse fail").unwrap();
        assert!(convo < r.find("atom: The lexer skips").unwrap());
        assert!(r.ends_with("# Request to rewrite\nfix that"));
        assert_eq!(tidy("```text\nDo the thing.\n```"), "Do the thing.");
        assert_eq!(tidy("\"Do the thing.\""), "Do the thing.");
        assert_eq!(clip_chars("abcdef", 3), "abc…");
    }

    /// A local model that answers one request with `reply`; returns its URL and the body it got.
    fn model(reply: &'static str) -> (String, thread::JoinHandle<String>) {
        use std::io::{BufRead, BufReader, Read, Write};
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://127.0.0.1:{}/v1", l.local_addr().unwrap().port());
        let h = thread::spawn(move || {
            let (s, _) = l.accept().unwrap();
            let (mut r, mut w) = (BufReader::new(s.try_clone().unwrap()), s);
            let mut len = 0;
            loop {
                let mut line = String::new();
                r.read_line(&mut line).unwrap();
                if line == "\r\n" {
                    break;
                }
                if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    len = v.trim().parse().unwrap();
                }
            }
            let mut body = vec![0; len];
            r.read_exact(&mut body).unwrap();
            let chunk = serde_json::json!({"choices": [{"index": 0, "delta": {"content": reply}, "finish_reason": "stop"}]});
            let out = format!("data: {chunk}\n\ndata: [DONE]\n\n");
            let _ = write!(w, "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\n\r\n{out}", out.len());
            String::from_utf8(body).unwrap()
        });
        (url, h)
    }

    fn cfg(base_url: String) -> Config {
        Config {
            raw: Value::Null,
            auth: crate::config::Auth::OpenAI,
            base_url,
            api_key: "x".into(),
            model: "m".into(),
            max_tokens: 100,
            effort: Some("max".into()),
            compact_at: 1 << 30,
            fallbacks: false,
            threads: false,
            eager: false,
            fast: false,
            keepalive_min: 0,
            compact_auto: false,
            compact_cap: 0,
            search: Default::default(),
            subagent_model: None,
            show_thinking: false,
        }
    }

    #[test]
    fn enhancing_replaces_the_draft_and_can_be_undone() {
        let (mut ui, _cmds) = test_ui();
        let (tx, rx) = mpsc::channel();
        ui.tx = Some(tx);
        let (url, server) = model("Fix tab handling in `src/lexer.rs`, then run `cargo test`.");
        ui.live = Some(cfg(url));
        ui.set_input("fix tabs");
        ui.enhance_key();
        assert!(ui.enhancing.is_some());
        assert!(strip_ansi(&ui.footer(100)).contains("enhancing your prompt"));
        let msg = rx.recv_timeout(Duration::from_secs(10)).unwrap();
        ui.handle(msg);
        assert_eq!(ui.input.iter().collect::<String>(), "Fix tab handling in `src/lexer.rs`, then run `cargo test`.");
        assert!(ui.enhancing.is_none() && ui.toast.as_ref().is_some_and(|t| t.0.contains("prompt enhanced")));
        let body = server.join().unwrap();
        assert!(body.contains("You rewrite a developer's request for atom") && body.contains("# Request to rewrite\\nfix tabs"), "{body}");
        // Ctrl+G on the untouched rewrite brings the original back.
        ui.on_key(KeyEvent::new(KeyCode::Char('g'), KeyModifiers::CONTROL));
        assert_eq!(ui.input.iter().collect::<String>(), "fix tabs");
    }

    #[test]
    fn enhancing_never_overwrites_a_changed_draft_and_can_be_cancelled() {
        let (mut ui, _cmds) = test_ui();
        ui.enhancing = Some(("old draft".into(), Arc::default()));
        ui.set_input("new words");
        ui.enhanced("old draft".into(), Ok("rewrite".into()));
        assert_eq!(ui.input.iter().collect::<String>(), "new words");
        assert!(ui.toast.as_ref().is_some_and(|t| t.0.contains("dropped")));
        let cancel = Arc::new(AtomicBool::new(false));
        ui.enhancing = Some(("new words".into(), cancel.clone()));
        ui.enhance_key();
        assert!(cancel.load(Relaxed) && ui.enhancing.is_none());
        ui.set_input("");
        ui.enhance_key();
        assert!(ui.toast.as_ref().is_some_and(|t| t.0.contains("type a prompt first")));
        // `/enhance TEXT` puts the text in the composer, where the rewrite will land.
        ui.command("enhance fix the flaky test");
        assert_eq!(ui.input.iter().collect::<String>(), "fix the flaky test");
        assert!(ui.toast.as_ref().is_some_and(|t| t.0.contains("no model")));
    }
}
