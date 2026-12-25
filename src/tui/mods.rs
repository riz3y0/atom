//! What installed mods change in the interface: colours, words, keys, commands and hooks.
use super::*;
use crate::mods::{self, Action, Rgb, session};

/// The placeholder each theme colour stands for. `glow` is the light itself (see `light_up`).
fn escape(color: &str) -> Option<&'static str> {
    Some(match color {
        "accent" => ACCENT,
        "text" => LAVENDER,
        "muted" => PLUM_MUTED,
        "faint" => PLUM_FAINT,
        "cyan" => CYAN,
        "blue" => VIOLET,
        "deep" => VIOLET_DEEP,
        "pink" => PINK_GLOW,
        "red" => RED,
        "green" => GREEN,
        "yellow" => YELLOW,
        "panel" => BG_VELVET,
        "select" => BG_SELECT,
        "card" => BG_CARD_HDR,
        "diff_add" => BG_DIFF_ADD,
        "diff_del" => BG_DIFF_DEL,
        "diff_hunk" => BG_DIFF_HUNK,
        _ => return None,
    })
}

/// A pressed key as mods write it: `ctrl+t`, `alt+shift+x`, `f6`.
fn key_name(k: KeyEvent) -> Option<String> {
    let has = |m| k.modifiers.contains(m);
    let (key, shift) = match k.code {
        KeyCode::Char(c) => (c.to_lowercase().to_string(), c.is_uppercase() || (c.is_alphabetic() && has(KeyModifiers::SHIFT))),
        KeyCode::F(n) => (format!("f{n}"), has(KeyModifiers::SHIFT)),
        _ => return None,
    };
    let (ctrl, alt) = (has(KeyModifiers::CONTROL), has(KeyModifiers::ALT));
    Some(format!("{}{}{}{key}", if ctrl { "ctrl+" } else { "" }, if alt { "alt+" } else { "" }, if shift { "shift+" } else { "" }))
}

pub(super) fn mark() -> String {
    session().look.mark.clone().unwrap_or_else(|| "✦".into())
}

pub(super) fn brand() -> String {
    session().look.brand.clone().unwrap_or_else(|| "atom".into())
}

/// The sign in front of what you type.
pub(super) fn prompt() -> String {
    session().look.prompt.clone().unwrap_or_else(|| "❯".into())
}

pub(super) fn placeholder() -> String {
    session().look.placeholder.clone().unwrap_or_else(|| "ask anything · @file to reference · / for commands".into())
}

pub(super) fn thinking() -> String {
    session().look.thinking.clone().unwrap_or_else(|| "Thinking".into())
}

impl Ui {
    pub(super) fn theme_color(&self, name: &str) -> Option<Rgb> {
        session().themes.get(&self.theme)?.get(name).copied()
    }

    /// What replaces each colour placeholder in a frame; the theme's go first.
    pub(super) fn tints(&self) -> Vec<(&'static str, String)> {
        let mods = session();
        let theme = mods.themes.get(&self.theme).into_iter().flatten();
        let own = theme.filter_map(|(name, &(r, g, b))| {
            let old = escape(name)?;
            Some((old, format!("\x1b[{};2;{r};{g};{b}m", if old.starts_with("\x1b[48") { 48 } else { 38 })))
        });
        own.chain(glow::tints()).collect()
    }

    /// A header or footer template with this session's values in it.
    fn fill(&self, id: &str, template: &str) -> String {
        let s = &self.stats;
        let mut out = template.to_string();
        for (field, value) in [
            ("{model}", self.o.model.clone()),
            ("{effort}", self.o.effort.clone().unwrap_or_else(|| "default".into())),
            ("{cwd}", self.cwd.clone()),
            ("{branch}", self.git_branch.clone().unwrap_or_default()),
            ("{context}", if s.limit > 0 { format!("{}/{}", k(s.ctx), k(s.limit)) } else { k(s.ctx) }),
            ("{cache}", format!("{}%", s.hit)),
            ("{cost}", format!("${:.2}", s.cost)),
            ("{session}", self.session.clone()),
            ("{status}", self.mod_status.get(id).cloned().unwrap_or_default()),
        ] {
            if out.contains(field) {
                out = out.replace(field, &value);
            }
        }
        trunc(sanitize_raw(&out).trim().trim_end_matches('·').trim_end(), 80)
    }

    pub(super) fn mod_header(&self) -> Vec<String> {
        session().headers.iter().map(|(id, t)| self.fill(id, t)).filter(|t| !t.is_empty()).collect()
    }

    pub(super) fn mod_footer(&self) -> Option<String> {
        session().footer.as_ref().map(|(id, t)| self.fill(id, t))
    }

    /// Runs what mods want done at `event`; `tool` is the one it is about.
    pub(super) fn fire(&mut self, event: &str, tool: &str, message: &str) {
        let mods = session();
        let mut said = vec![];
        for h in mods.hooks.get(event).into_iter().flatten().filter(|h| tool.is_empty() || h.wants(tool)) {
            said.extend(h.toast.as_ref().map(|t| format!("{} · {t}", h.id)));
            // Around a tool, `tools::run` runs the commands itself: they can stop it or add to its output.
            if let (Some(tx), "") = (self.tx.clone(), tool) {
                mods::in_background(h, event, message, move |line, warn| {
                    let _ = tx.send(Msg::ModSays(line, warn));
                });
            }
        }
        if !said.is_empty() {
            self.show_toast(said.join("  ·  "), false);
        }
    }

    /// Starts the status commands of the mods loaded now.
    pub(super) fn watch_mods(&mut self) {
        self.mod_status.clear();
        let Some(tx) = &self.tx else { return };
        for (id, status) in &session().statuses {
            let (tx, name) = (tx.clone(), id.clone());
            mods::watch(id, status, move |text| tx.send(Msg::ModStatus(name.clone(), text)).is_ok());
        }
    }

    /// `/mods …`: manages them, and shows at once what that changed.
    pub(super) fn mods_cmd(&mut self, arg: &str) {
        let busy = self.running || crate::agent::background_running();
        let before = session().generation;
        let result = mods::interactive(arg, busy).unwrap_or_else(|e| format!("mods: {e}"));
        for line in result.lines() {
            self.note(line);
        }
        let mods = session();
        if mods.generation != before {
            if !mods.themes.contains_key(&self.theme) && self.theme != "default" {
                self.theme = mods.settings.get("theme").and_then(Value::as_str).unwrap_or_default().into();
            }
            self.watch_mods();
        }
    }

    pub(super) fn theme_cmd(&mut self, arg: &str) {
        let mods = session();
        if arg == "default" || mods.themes.contains_key(arg) {
            self.theme = arg.into();
            self.show_toast(format!("theme {arg} · /settings theme {arg} keeps it"), false);
        } else {
            self.note(format!("Themes · default  {}", mods.themes.keys().cloned().collect::<Vec<_>>().join("  ")));
        }
    }

    /// Runs what a mod put on this key. False when there is nothing.
    pub(super) fn mod_key(&mut self, k: KeyEvent) -> bool {
        let mods = session();
        if mods.keys.is_empty() {
            return false;
        }
        let Some(does) = key_name(k).and_then(|name| mods.keys.get(&name)) else { return false };
        if let Some(c) = does.strip_prefix('/') {
            self.command(c);
        } else if does.starts_with('!') {
            self.submit(does.clone());
        } else {
            let text: Vec<char> = does.chars().collect();
            let end = self.cur + text.len();
            self.input.splice(self.cur..self.cur, text);
            self.cur = end;
            self.reset_menu_sel();
            self.on_input_changed();
        }
        true
    }

    /// A slash command that isn't atom's own. False when no mod has it.
    pub(super) fn mod_command(&mut self, name: &str, arg: &str) -> bool {
        let mods = session();
        let Some(cmd) = mods.command(name) else { return false };
        match &cmd.action {
            Action::Prompt { text, send } => {
                let text = mods::expand(text, arg);
                if *send {
                    self.submit(text);
                } else {
                    self.set_input(&text);
                    self.show_toast("draft from a mod · review and press Enter to send", false);
                }
            }
            Action::Run(_) if self.running => self.note("busy; press esc to interrupt first"),
            Action::Run(script) => {
                self.items.push(Item::new(Kind::User(format!("/{name} {arg}").trim_end().into())));
                self.begin("running");
                self.send(Cmd::Shell(tools::parameterized_script(script, ["args"].into_iter(), &serde_json::json!({"args": arg}))));
            }
            Action::Do(steps) => {
                for step in steps {
                    let step = &step[1..];
                    let name = step.split(' ').next().unwrap_or("");
                    // A list that runs a list could run itself.
                    if mods.command(name).is_some_and(|c| matches!(c.action, Action::Do(_))) {
                        self.note(format!("/{name} is itself a list of commands; skipped"));
                    } else {
                        self.command(step);
                    }
                }
            }
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_have_one_name() {
        let name = |code, m| key_name(KeyEvent::new(code, m)).unwrap_or_default();
        assert_eq!(name(KeyCode::Char('t'), KeyModifiers::CONTROL), "ctrl+t");
        assert_eq!(name(KeyCode::Char('X'), KeyModifiers::ALT), "alt+shift+x");
        assert_eq!(name(KeyCode::Char('x'), KeyModifiers::ALT | KeyModifiers::SHIFT), "alt+shift+x");
        assert_eq!(name(KeyCode::F(6), KeyModifiers::NONE), "f6");
        assert_eq!(name(KeyCode::Enter, KeyModifiers::CONTROL), "");
    }

    #[test]
    fn every_theme_colour_has_a_place() {
        for c in mods::COLORS {
            assert!(c == "glow" || escape(c).is_some(), "{c}");
        }
    }

    #[test]
    fn templates_show_the_session() {
        let (mut ui, _rx) = super::super::tests::test_ui();
        ui.git_branch = Some("main".into());
        ui.mod_status.insert("x".into(), "±3".into());
        assert_eq!(ui.fill("x", "{model} on {branch} {status}"), "test-model on main ±3");
        assert_eq!(ui.fill("y", "{branch} · {status}"), "main");
    }
}
