//! Local views. The composer, transcript scroll and queue stay intact underneath.
use super::*;

pub(super) enum Panel {
    Session { top: usize },
    History { query: String, selected: usize },
}

fn matches_history<'a>(hist: &'a [String], query: &str) -> Vec<&'a str> {
    let query = query.to_lowercase();
    let mut seen = std::collections::HashSet::new();
    hist.iter()
        .rev()
        .map(String::as_str)
        .filter(|s| seen.insert(*s) && (query.is_empty() || s.to_lowercase().contains(&query)))
        .collect()
}

fn line(s: &str) -> String {
    sanitize_raw(s)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

impl Ui {
    pub(super) fn panel_key(&mut self, k: KeyEvent) -> bool {
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        let recall = ctrl && k.code == KeyCode::Char('r');
        if self.panel.is_none() {
            self.panel = match k.code {
                KeyCode::F(2) => Some(Panel::Session { top: 0 }),
                _ if recall => Some(Panel::History {
                    query: String::new(),
                    selected: 0,
                }),
                _ => return false,
            };
            self.ctrl_c_at = None;
            self.clear_rewind_hint();
            return true;
        }
        let page = self.last_h.saturating_sub(3).max(1);
        let delta = match k.code {
            KeyCode::Up => -1,
            KeyCode::Down => 1,
            KeyCode::PageUp => -(page as isize),
            KeyCode::PageDown => page as isize,
            _ if recall => 1,
            _ => 0,
        };
        if matches!(k.code, KeyCode::Esc | KeyCode::F(2)) || (ctrl && k.code == KeyCode::Char('c'))
        {
            self.panel = None;
        } else if let Some(Panel::Session { top }) = &mut self.panel {
            *top = match k.code {
                KeyCode::Home => 0,
                KeyCode::End => usize::MAX,
                KeyCode::Char('q') => {
                    self.panel = None;
                    return true;
                }
                _ => top.saturating_add_signed(delta),
            };
        } else if let Some(Panel::History { query, selected }) = &mut self.panel {
            match k.code {
                KeyCode::Enter => {
                    if let Some(s) = matches_history(&self.hist, query).get(*selected) {
                        let draft = s.to_string();
                        self.panel = None;
                        self.hidx = self.hist.len();
                        self.set_input(&draft);
                    }
                }
                KeyCode::Backspace => {
                    query.pop();
                    *selected = 0;
                }
                KeyCode::Char(c) if !ctrl && !c.is_control() => {
                    query.push(c);
                    *selected = 0;
                }
                _ => {
                    let end = matches_history(&self.hist, query).len().saturating_sub(1);
                    *selected = selected.saturating_add_signed(delta).min(end);
                }
            }
        }
        true
    }

    pub(super) fn panel_rows(&mut self, w: usize, h: usize) -> Vec<String> {
        let mut rows = vec![self.header(w)];
        let space = h.saturating_sub(3);
        let hint;
        match self.panel.as_ref().unwrap() {
            Panel::History { query, selected } => {
                let hits = matches_history(&self.hist, query);
                rows.push(format!(
                    " {BOLD}{CYAN}History{RST}  {}▏  {PLUM_MUTED}{} matches{RST}",
                    line(query),
                    hits.len()
                ));
                if hits.is_empty() {
                    rows.push(format!("  {PLUM_MUTED}No matching prompts{RST}"));
                }
                let start = selected
                    .saturating_sub(space / 2)
                    .min(hits.len().saturating_sub(space));
                for (i, hit) in hits.iter().enumerate().skip(start).take(space) {
                    let (mark, color) = if i == *selected {
                        ("›", BG_SELECT)
                    } else {
                        (" ", PLUM_MUTED)
                    };
                    rows.push(format!("{color} {mark} {}{RST}", line(hit)));
                }
                hint = "Enter edit   Esc cancel   ↑↓ select   Ctrl+R older";
            }
            Panel::Session { top } => {
                let body = self.session_rows(w);
                let top = (*top).min(body.len().saturating_sub(space));
                rows.push(format!(
                    " {BOLD}{CYAN}Session{RST}  {PLUM_MUTED}{}–{} / {}{RST}",
                    top + 1,
                    (top + space).min(body.len()),
                    body.len()
                ));
                rows.extend(body.into_iter().skip(top).take(space));
                self.panel = Some(Panel::Session { top });
                hint = "Esc close   ↑↓ scroll   PgUp/PgDn   Home/End";
            }
        }
        rows.resize(h.saturating_sub(1), String::new());
        rows.push(format!(" {PLUM_MUTED}{hint}{RST}"));
        rows.into_iter().map(|r| trunc_styled(&r, w)).collect()
    }

    fn session_rows(&self, w: usize) -> Vec<String> {
        let mut rows = vec![];
        let mut add = |label: &str, color: &str, value: &str| {
            let width = w.saturating_sub(11).max(1);
            for (i, part) in wrap(&line(value), width).iter().enumerate() {
                let key = if i == 0 { label } else { "" };
                rows.push(format!(" {color}{key:<8}{RST} {part}"));
            }
        };
        let ledger = &self.evidence;
        let state = match ledger.verified_state() {
            Some(true) => "Latest check passed after the last code edit",
            Some(false) if ledger.last_checks.last().is_some_and(|c| !c.ok) => "Last check failed",
            Some(false) => "Code changed since the last passing check",
            None => "No tracked code edits",
        };
        add("Checks", CYAN, state);
        for c in ledger.last_checks.iter().rev() {
            let (tag, color) = match (c.ok, c.stale) {
                (true, false) => ("✓ pass", GREEN),
                (false, false) => ("× fail", RED),
                (true, true) => ("✓ stale", PLUM_MUTED),
                (false, true) => ("× stale", PLUM_MUTED),
            };
            add(tag, color, &c.command);
            add("", color, &c.summary);
        }
        add(
            "Files",
            CYAN,
            &format!("{} touched this session", ledger.modified_files.len()),
        );
        for path in &ledger.modified_files {
            add("", PLUM_MUTED, path);
        }
        if !self.todos.is_empty() {
            add(
                "Plan",
                CYAN,
                &format!(
                    "{} of {} done",
                    self.todos.iter().filter(|(_, s)| s == "done").count(),
                    self.todos.len()
                ),
            );
            for (text, status) in &self.todos {
                add(
                    status,
                    if status == "doing" {
                        YELLOW
                    } else {
                        PLUM_MUTED
                    },
                    text,
                );
            }
        }
        for cp in self.checkpoints.iter().rev().take(5) {
            add(
                &format!("#{}", cp.id),
                ORCHID,
                &format!("{} · {} files", cp.label, cp.files.len()),
            );
        }
        let st = self.stats;
        add(
            "Context",
            CYAN,
            &format!(
                "{} / {} tokens · {}% cache hit",
                k(st.ctx),
                k(st.limit),
                st.hit
            ),
        );
        add(
            "Usage",
            CYAN,
            &format!("{} output · {} pruned", k(st.out), k(st.saved_tokens)),
        );
        if st.cost > 0.0 {
            add("Cost", CYAN, &format!("${:.4} estimated", st.cost));
        }
        add("Model", CYAN, &self.o.model);
        add("Folder", CYAN, &self.cwd);
        add("Session", CYAN, &self.session);
        rows
    }
}
