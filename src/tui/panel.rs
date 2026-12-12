//! Local views. The composer, transcript scroll and queue stay intact underneath.
use super::*;

pub(super) enum Panel {
    View {
        title: String,
        rows: Vec<String>,
        top: usize,
    },
    Palette {
        query: String,
        selected: usize,
        entries: Vec<(String, String)>,
    },
    Timeline {
        selected: usize,
        confirm: bool,
    },
    Session {
        top: usize,
    },
    History {
        query: String,
        selected: usize,
    },
    /// Every tool call of the session, oldest first; `detail` scrolls the selected one.
    Tools {
        selected: usize,
        detail: Option<usize>,
    },
}

fn calls(items: &[Item]) -> Vec<&Kind> {
    items.iter().map(|i| &i.kind).filter(|k| matches!(k, Kind::Tool { .. })).collect()
}

fn failed(k: &Kind) -> bool {
    matches!(k, Kind::Tool { wait: None, done: Some((false, _)), .. })
}

fn round_of(k: &Kind) -> u64 {
    match k {
        Kind::Tool { round, .. } => *round,
        _ => 0,
    }
}

/// `glyph Title(arg)` and the call's state, for the list and the detail header.
fn call_head(k: &Kind, stopping: &[String]) -> (String, String) {
    let Kind::Tool { id, name, input, wait, start, dur, done, .. } = k else {
        return (String::new(), String::new());
    };
    let (glyph, state) = match (wait, done) {
        (Some(st @ CallState::Queued(_)), _) => (format!("{PLUM_FAINT}○"), state_text(st).to_string()),
        (Some(st @ CallState::Approval), _) => (format!("{YELLOW}◐"), state_text(st).to_string()),
        (Some(st @ CallState::Denied), _) => (format!("{RED}⊘"), state_text(st).to_string()),
        (Some(st), _) => (format!("{PLUM_FAINT}–"), state_text(st).to_string()),
        (None, None) if stopping.contains(id) => (format!("{YELLOW}⋯"), format!("cancelling… {}", fmt_dur(start.elapsed()))),
        (None, None) => (format!("{CYAN}⋯"), format!("running {}", fmt_dur(start.elapsed()))),
        (None, Some((true, _))) => (format!("{GREEN}✓"), dur.map(fmt_dur).unwrap_or_default()),
        (None, Some((false, out))) => (
            format!("{RED}✗"),
            format!("failed · {}", line(out.lines().find(|l| !l.trim().is_empty()).unwrap_or(""))),
        ),
    };
    let (icon, col) = tool_badge(name);
    (format!("{glyph}{RST} {col}{icon}{RST} {}({})", line(&tool_title(name)), line(&tool_arg(name, input))), state)
}

/// Arguments as `key value`, with multi-line strings shown as text.
fn argument_rows(input: &Value, w: usize) -> Vec<String> {
    let Some(obj) = input.as_object() else {
        return vec![format!("  {}", line(&input.to_string()))];
    };
    let mut rows = vec![];
    for (k, v) in obj {
        match v.as_str() {
            Some(t) if t.contains('\n') || t.chars().count() + k.len() + 4 > w => {
                rows.push(format!("  {CYAN}{}{RST}", line(k)));
                let clean = sanitize_raw(t);
                let lines: Vec<&str> = clean.lines().collect();
                rows.extend(lines.iter().take(400).map(|l| format!("    {PLUM_FAINT}│{RST} {l}")));
                if lines.len() > 400 {
                    rows.push(format!("    {PLUM_MUTED}… {} more lines{RST}", lines.len() - 400));
                }
            }
            Some(t) => rows.push(format!("  {CYAN}{}{RST}  {}", line(k), line(t))),
            None => rows.push(format!("  {CYAN}{}{RST}  {}", line(k), line(&v.to_string()))),
        }
    }
    rows
}

fn detail_rows(all: &[&Kind], at: usize, w: usize, stopping: &[String]) -> Vec<String> {
    let Some(k @ Kind::Tool { id, name, input, round, batch, wait, queued, start, dur, done, .. }) = all.get(at).copied() else {
        return vec![];
    };
    let (head, state) = call_head(k, stopping);
    let mut rows = vec![format!(" {BOLD}{head}{RST}")];
    let mut times = vec![state];
    if wait.is_none() && (done.is_none() || dur.is_some()) {
        times.push(format!("queued {}", fmt_dur(start.duration_since(*queued))));
        if done.is_some() && dur.is_some() {
            times.push(format!("ran {}", fmt_dur(dur.unwrap_or_default())));
        }
    }
    rows.push(format!(" {PLUM_MUTED}{}{RST}", times.join(" · ")));
    let group: Vec<_> = all.iter().filter(|c| round_of(c) == *round).collect();
    let pos = group.iter().position(|c| std::ptr::eq(**c, k)).unwrap_or(0) + 1;
    let mut ids = format!("call {pos} of {} · id {}", group.len(), line(id));
    if let Some(b) = batch {
        ids += &format!(" · in batch {}", line(b));
    }
    rows.push(format!(" {PLUM_FAINT}{ids}{RST}"));
    rows.push(String::new());
    rows.push(format!(" {CYAN}Arguments{RST}"));
    rows.extend(argument_rows(input, w));
    let Some((ok, out)) = done.as_ref().filter(|_| wait.is_none()) else {
        return rows;
    };
    let lw = w.saturating_sub(6).max(1);
    let clean = sanitize_raw(out);
    let diff: Vec<String> = match name.as_str() {
        "edit" if *ok => edit_diff_lines(input, out),
        "patch" => sanitize_raw(input["diff"].as_str().unwrap_or("")).lines().map(String::from).collect(),
        _ => vec![],
    };
    if !diff.is_empty() {
        rows.push(String::new());
        rows.push(format!(" {CYAN}Diff{RST}"));
        rows.extend(render_diff_card_lines(&diff, lw, 400).0.into_iter().map(|r| format!("  {r}")));
    }
    let (notices, _) = extract_post_edit_notices(&clean);
    if !notices.is_empty() {
        rows.push(String::new());
        rows.push(format!(" {CYAN}Diagnostics{RST}"));
        rows.extend(render_post_edit_notices(&notices, lw, true).into_iter().map(|r| format!("  {r}")));
    }
    rows.push(String::new());
    rows.push(format!(" {CYAN}Output{RST}"));
    let lines: Vec<&str> = clean.lines().collect();
    let col = if *ok { "" } else { RED };
    rows.extend(lines.iter().take(2000).map(|l| format!("  {col}{l}{RST}")));
    if lines.len() > 2000 {
        rows.push(format!("  {PLUM_MUTED}… {} more lines{RST}", lines.len() - 2000));
    }
    rows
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

fn timeline(entries: &[CheckpointSummary]) -> Vec<(String, usize, Option<usize>)> {
    let mut rows = vec![];
    for e in entries.iter().rev() {
        rows.push((
            format!(
                "◆ #{}  {}  {}",
                e.id,
                line(&e.checks.join(" · ")),
                line(&e.label)
            ),
            e.id,
            None,
        ));
        for (i, p) in e.files.iter().enumerate() {
            rows.push((format!("  └ {}", line(p)), e.id, Some(i)))
        }
    }
    rows
}

fn ranked<'a>(entries: &'a [(String, String)], q: &str) -> Vec<&'a (String, String)> {
    let mut hits = entries
        .iter()
        .filter_map(|e| fuzzy_score(&format!("{} {}", e.0, e.1), q).map(|score| (score, e)))
        .collect::<Vec<_>>();
    if !q.is_empty() {
        hits.sort_by_key(|e| std::cmp::Reverse(e.0))
    }
    hits.into_iter().map(|(_, e)| e).collect()
}
impl Ui {
    /// The tool view opens on the latest response's first failure, else the latest call.
    pub(super) fn tools_panel(&self) -> Panel {
        let all = calls(&self.items);
        let last = all.last().map_or(0, |k| round_of(k));
        let selected = all
            .iter()
            .position(|k| round_of(k) == last && failed(k))
            .unwrap_or(all.len().saturating_sub(1));
        Panel::Tools { selected, detail: None }
    }

    /// Keys for the tool view; false hands the key to the shared panel handling.
    fn tools_key(&mut self, code: KeyCode, delta: isize) -> bool {
        if !matches!(self.panel, Some(Panel::Tools { .. })) {
            return false;
        }
        let all = calls(&self.items);
        let n = all.len();
        let Some(Panel::Tools { selected, detail }) = &mut self.panel else {
            return false;
        };
        let path = all.get(*selected).and_then(|k| match k {
            Kind::Tool { input, .. } => input["path"].as_str().map(String::from),
            _ => None,
        });
        let running = all.get(*selected).and_then(|k| match k {
            Kind::Tool { id, name, input, wait: None, done: None, .. } => Some((id.clone(), format!("{}({})", tool_title(name), line(&tool_arg(name, input))))),
            _ => None,
        });
        match (detail.as_mut(), code) {
            (_, KeyCode::F(2)) | (None, KeyCode::Esc) => return false,
            (_, KeyCode::Char('c')) => {
                let out = all.get(*selected).and_then(|k| match k {
                    Kind::Tool { wait: None, done: Some((_, out)), .. } => Some(out.clone()),
                    _ => None,
                });
                match out {
                    Some(o) => self.copy(&o, "tool output"),
                    None => self.show_toast("this call has no output yet", true),
                }
            }
            // Stop one call; Esc still interrupts the whole turn.
            (_, KeyCode::Char('x')) => match running {
                Some((id, label)) if crate::agent::cancel_call(&id) => {
                    self.stopping.push(id);
                    self.show_toast(format!("cancelling {label}"), false);
                }
                Some(_) => self.show_toast("this call can't be cancelled on its own; Esc interrupts the turn", true),
                None => self.show_toast("only a running call can be cancelled", true),
            },
            (_, KeyCode::Char('o')) => {
                let Some(p) = path else { return true };
                self.panel = None;
                self.command(&format!("workspace {p}"));
            }
            (Some(_), KeyCode::Esc | KeyCode::Enter | KeyCode::Left | KeyCode::Backspace) => *detail = None,
            (Some(top), KeyCode::Home) => *top = 0,
            (Some(top), KeyCode::End) => *top = usize::MAX,
            (Some(top), _) => *top = top.saturating_add_signed(delta),
            (None, KeyCode::Enter | KeyCode::Right) if n > 0 => *detail = Some(0),
            (None, KeyCode::Char('f')) => {
                let next = (1..=n).map(|d| (*selected + d) % n).find(|&i| failed(all[i]));
                *selected = next.unwrap_or(*selected);
            }
            (None, KeyCode::Home) => *selected = 0,
            (None, KeyCode::End) => *selected = n.saturating_sub(1),
            (None, _) => *selected = selected.saturating_add_signed(delta).min(n.saturating_sub(1)),
        }
        true
    }

    pub(super) fn palette(&self) -> Panel {
        let mut entries: Vec<_> = COMMANDS
            .iter()
            .map(|(n, d, _)| (format!("/{n}"), d.to_string()))
            .collect();
        for (n, d, _) in crate::plugins::ACTIONS {
            entries.push((format!("/plugins {n}"), d.to_string()))
        }
        for (n, c) in &crate::plugins::session().commands {
            entries.push((format!("/{n}"), c.description.clone()))
        }
        for (n, d) in EFFORTS {
            entries.push((format!("/effort {n}"), d.to_string()))
        }
        for (n, d) in SLIM_MODES {
            entries.push((format!("/slim {n}"), d.to_string()))
        }
        for (m, _) in &self.models {
            entries.push((format!("/model {m}"), "switch model".into()))
        }
        for s in crate::agent::list_sessions(&std::env::current_dir().unwrap_or_default()) {
            entries.push((format!("/resume {}", s.id), s.title))
        }
        Panel::Palette {
            query: String::new(),
            selected: 0,
            entries,
        }
    }

    pub(super) fn panel_key(&mut self, k: KeyEvent) -> bool {
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        let recall = ctrl && k.code == KeyCode::Char('r');
        if self.panel.is_none() {
            if k.code == KeyCode::F(4) {
                self.command("workspace");
                return true;
            }
            self.panel = match k.code {
                KeyCode::Char('p') if ctrl => Some(self.palette()),
                KeyCode::F(3) => Some(Panel::Timeline {
                    selected: 0,
                    confirm: false,
                }),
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
        if !ctrl && self.tools_key(k.code, delta) {
            return true;
        }
        if matches!(k.code, KeyCode::Esc | KeyCode::F(2)) || (ctrl && k.code == KeyCode::Char('c'))
        {
            self.panel = None;
        } else if let Some(Panel::Palette {
            query,
            selected,
            entries,
        }) = &mut self.panel
        {
            match k.code {
                KeyCode::Enter => {
                    if let Some(e) = ranked(entries, query).get(*selected) {
                        let action = e.0.clone();
                        self.panel = None;
                        match action.as_str() {
                            "/status" | "/timeline" | "/workspace" | "/help" | "/context" | "/tools" => {
                                self.command(&action[1..])
                            }
                            _ => self.set_input(&format!("{action} ")),
                        }
                    }
                }
                KeyCode::Backspace => {
                    query.pop();
                    *selected = 0
                }
                KeyCode::Char(c) if !ctrl && !c.is_control() => {
                    query.push(c);
                    *selected = 0
                }
                _ => {
                    *selected = selected
                        .saturating_add_signed(delta)
                        .min(ranked(entries, query).len().saturating_sub(1))
                }
            }
        } else if let Some(Panel::Timeline { selected, confirm }) = &mut self.panel {
            let items = timeline(&self.checkpoints);
            if let Some((_, id, index)) = items.get(*selected) {
                if *confirm && k.code == KeyCode::Char('y') {
                    self.panel = None;
                    if self.running || crate::agent::background_running() {
                        self.note("Wait for active work before restoring")
                    } else {
                        self.send(match index {
                            Some(i) => Cmd::Restore(*id, *i),
                            None => Cmd::Undo(Some(*id)),
                        })
                    }
                } else {
                    *confirm = k.code == KeyCode::Enter;
                    *selected = selected.saturating_add_signed(delta).min(items.len() - 1);
                }
            }
        } else if let Some(Panel::Session { top } | Panel::View { top, .. }) = &mut self.panel {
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
            Panel::Palette {
                query,
                selected,
                entries,
            } => {
                let hits = ranked(entries, query);
                rows.push(format!(
                    " {CYAN}Commands{RST}  {}▏  {} matches",
                    line(query),
                    hits.len()
                ));
                for (i, (action, desc)) in hits
                    .iter()
                    .enumerate()
                    .skip(selected.saturating_sub(space / 2))
                    .take(space)
                {
                    rows.push(format!(
                        "{} {}   {}{RST}",
                        if i == *selected {
                            BG_SELECT
                        } else {
                            PLUM_MUTED
                        },
                        line(action),
                        line(desc)
                    ));
                }
                hint = "Enter open view or edit command   Esc cancel";
            }
            Panel::Timeline { selected, confirm } => {
                let items = timeline(&self.checkpoints);
                rows.push(format!(
                    " {CYAN}Time Machine{RST}   {} edited turns",
                    self.checkpoints.len()
                ));
                for (i, (s, _, _)) in items
                    .iter()
                    .enumerate()
                    .skip(selected.saturating_sub(space / 2))
                    .take(space)
                {
                    rows.push(format!(
                        "{} {s}{RST}",
                        if i == *selected {
                            BG_SELECT
                        } else {
                            PLUM_MUTED
                        }
                    ));
                }
                hint = if *confirm {
                    if items.get(*selected).is_some_and(|x| x.2.is_some()) {
                        "y overwrite this file with pre-turn version · Esc cancel"
                    } else {
                        "y undo this turn AND all newer edits · Esc cancel"
                    }
                } else {
                    "↑↓ select turn or file   Enter restore   Esc close"
                };
            }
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
            Panel::View {
                title,
                rows: body,
                top,
            } => {
                let at = (*top).min(body.len().saturating_sub(space));
                rows.push(format!(
                    " {CYAN}{}{RST}   {} / {}",
                    line(title),
                    (at + space).min(body.len()),
                    body.len()
                ));
                rows.extend(body.iter().skip(at).take(space).cloned());
                if let Some(Panel::View { top, .. }) = &mut self.panel {
                    *top = at;
                }
                hint = "Esc close   ↑↓ scroll   PgUp/PgDn   Home/End";
            }
            Panel::Tools { selected, detail } => {
                let (selected, detail) = (*selected, *detail);
                let all = calls(&self.items);
                match detail {
                    Some(top) => {
                        let body = detail_rows(&all, selected, w, &self.stopping);
                        let top = top.min(body.len().saturating_sub(space + 1));
                        rows.extend(body.into_iter().skip(top).take(space + 1));
                        self.panel = Some(Panel::Tools { selected, detail: Some(top) });
                        hint = "↑↓ scroll   c copy output   o open file   x cancel call   Enter/Esc back";
                    }
                    None => {
                        let running = all.iter().filter(|k| matches!(k, Kind::Tool { wait: None, done: None, .. })).count();
                        let fails = all.iter().filter(|k| failed(k)).count();
                        rows.push(format!(
                            " {BOLD}{CYAN}Tools{RST}  {PLUM_MUTED}{} calls · {running} running · {fails} failed{RST}",
                            all.len()
                        ));
                        if all.is_empty() {
                            rows.push(format!("  {PLUM_MUTED}No tool calls yet{RST}"));
                        }
                        // Call rows, with a separator where a new model response starts.
                        let mut list: Vec<(String, Option<usize>)> = vec![];
                        for (i, k) in all.iter().enumerate() {
                            let r = round_of(k);
                            if i == 0 || round_of(all[i - 1]) != r {
                                let n = all[i..].iter().take_while(|c| round_of(c) == r).count();
                                let label = if n == 1 { "1 call".into() } else { format!("{n} calls") };
                                list.push((format!("  {PLUM_FAINT}─ {label}{RST}"), None));
                            }
                            let (head, state) = call_head(k, &self.stopping);
                            let (mark, bg) = if i == selected { ("›", BG_SELECT) } else { (" ", "") };
                            let state_col = if failed(k) { RED } else { PLUM_MUTED };
                            list.push((format!("{bg} {mark} {head}  {state_col}{state}{RST}"), Some(i)));
                        }
                        let at = list.iter().position(|(_, c)| *c == Some(selected)).unwrap_or(0);
                        let start = at.saturating_sub(space / 2).min(list.len().saturating_sub(space));
                        rows.extend(list.into_iter().skip(start).take(space).map(|(r, _)| r));
                        hint = "↑↓ select   Enter details   f next failure   c copy output   x cancel   o open file   Esc close";
                    }
                }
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
