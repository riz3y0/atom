//! The mouse: what lies under it, what a click does and the light it casts.
//! Rows carry their targets as zero-width marks, which `lift` takes out before a frame is painted.
use super::glow::{NIGHT, WHITE, restyle, thumb_span};
use super::*;
use crossterm::event::MouseEvent;

/// How long the light around a resting pointer stays, and how long it takes to go out.
const REST: Duration = Duration::from_millis(1800);
const DIM_OUT: Duration = Duration::from_millis(700);
const DOUBLE_CLICK: Duration = Duration::from_millis(400);
/// How long a typed character glows, a new transcript entry takes to appear and streamed text cools.
const STRUCK: Duration = Duration::from_millis(450);
const APPEAR: Duration = Duration::from_millis(180);
const COOL: Duration = Duration::from_millis(350);

/// Something on screen that reacts to a click.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Hit {
    /// A key named on screen, by its place in `PRESS`.
    Key(usize),
    /// Something to start writing, by its place in `DRAFTS`.
    Draft(usize),
    /// A row of the popup above the composer.
    Menu(usize),
    /// A row of the open panel's list.
    Row(usize),
    /// An answer to an approval: yes, always, no.
    Choice(usize),
    /// A suggested answer to a question.
    Answer(usize),
    /// A transcript entry that folds.
    Item(usize),
    Composer,
    /// The transcript's scrollbar.
    Bar,
    /// The way back to the newest output.
    Bottom,
    /// The welcome atom.
    Atom,
    /// The microphone in the composer.
    Mic,
}

/// Keys as they are written on screen, and what pressing them sends.
const PRESS: [(&str, KeyCode, KeyModifiers); 23] = [
    ("f2", KeyCode::F(2), KeyModifiers::NONE),
    ("enter", KeyCode::Enter, KeyModifiers::NONE),
    ("esc", KeyCode::Esc, KeyModifiers::NONE),
    ("enter/esc", KeyCode::Esc, KeyModifiers::NONE),
    ("space", KeyCode::Char(' '), KeyModifiers::NONE),
    ("shift+tab", KeyCode::BackTab, KeyModifiers::SHIFT),
    ("⏵⏵", KeyCode::BackTab, KeyModifiers::SHIFT),
    ("ctrl+p", KeyCode::Char('p'), KeyModifiers::CONTROL),
    ("ctrl+r", KeyCode::Char('r'), KeyModifiers::CONTROL),
    ("ctrl+o", KeyCode::Char('o'), KeyModifiers::CONTROL),
    ("ctrl+b", KeyCode::Char('b'), KeyModifiers::CONTROL),
    ("ctrl+x", KeyCode::Char('x'), KeyModifiers::CONTROL),
    ("ctrl+g", KeyCode::Char('g'), KeyModifiers::CONTROL),
    // The spellings that work whatever is in the composer.
    ("ctrl+e", KeyCode::Char('e'), KeyModifiers::ALT),
    ("ctrl+enter", KeyCode::Char('s'), KeyModifiers::ALT),
    ("c", KeyCode::Char('c'), KeyModifiers::NONE),
    ("f", KeyCode::Char('f'), KeyModifiers::NONE),
    ("o", KeyCode::Char('o'), KeyModifiers::NONE),
    ("x", KeyCode::Char('x'), KeyModifiers::NONE),
    ("y", KeyCode::Char('y'), KeyModifiers::NONE),
    ("f3", KeyCode::F(3), KeyModifiers::NONE),
    ("f4", KeyCode::F(4), KeyModifiers::NONE),
    ("ctrl+t", KeyCode::Char('t'), KeyModifiers::CONTROL),
];
/// The session view, behind the telemetry and the plan.
pub(super) const SESSION: Hit = Hit::Key(0);

/// Words that start a draft, and what they put in the composer.
const DRAFTS: [(&str, &str); 7] = [
    ("/model", "/model "),
    ("/undo", "/undo "),
    ("/review", "/review"),
    ("/map", "/map"),
    ("/lottery", "/lottery"),
    ("@file", "@"),
    ("!cmd", "!"),
];
/// The model picker, behind the model's name.
pub(super) const MODELS: Hit = Hit::Draft(0);

/// Marks what follows as decoration, which selected text leaves out.
const ASIDE: &str = "\x1b[0z";
pub(super) const END: &str = "\x1b[z";

impl Hit {
    /// Starts a target that ends at `END`, or with its row.
    pub(super) fn start(self) -> String {
        let (kind, n) = match self {
            Hit::Key(n) => (1, n),
            Hit::Draft(n) => (2, n),
            Hit::Menu(n) => (3, n),
            Hit::Row(n) => (4, n),
            Hit::Choice(n) => (5, n),
            Hit::Answer(n) => (6, n),
            Hit::Item(n) => (7, n),
            Hit::Composer => (8, 0),
            Hit::Bar => (9, 0),
            Hit::Bottom => (10, 0),
            Hit::Atom => (11, 0),
            Hit::Mic => (12, 0),
        };
        format!("\x1b[{kind};{n}z")
    }

    fn parse(params: &str) -> Option<Hit> {
        let (kind, n) = params.split_once(';')?;
        let n = n.parse().ok()?;
        Some(match kind {
            "1" => Hit::Key(n),
            "2" => Hit::Draft(n),
            "3" => Hit::Menu(n),
            "4" => Hit::Row(n),
            "5" => Hit::Choice(n),
            "6" => Hit::Answer(n),
            "7" => Hit::Item(n),
            "8" => Hit::Composer,
            "9" => Hit::Bar,
            "10" => Hit::Bottom,
            "11" => Hit::Atom,
            "12" => Hit::Mic,
            _ => return None,
        })
    }

    /// What the first word of a hint stands for.
    fn named(word: &str) -> Option<Hit> {
        let word = word.trim_end_matches(':').to_lowercase();
        let key = PRESS.iter().position(|p| p.0 == word).map(Hit::Key);
        key.or_else(|| DRAFTS.iter().position(|d| d.0 == word).map(Hit::Draft))
    }
}

/// Makes `text` a target. Mark after cutting to width: `trunc` drops marks, `trunc_styled` keeps them.
pub(super) fn touch(hit: Hit, text: &str) -> String {
    format!("{}{text}{END}", hit.start())
}

/// Keeps `text` (a gutter, a frame) out of what a selection copies.
pub(super) fn aside(text: &str) -> String {
    format!("{ASIDE}{text}{END}")
}

/// `key action` pairs with the keys in their own colour, each a target when atom knows its key.
pub(super) fn hints(text: &str, sep: &str, key: &str, what: &str) -> String {
    let pair = |part: &str| {
        let (word, rest) = part.split_once(' ').unwrap_or((part, ""));
        let gap = if rest.is_empty() { "" } else { " " };
        let shown = format!("{key}{word}{RST}{gap}{what}{rest}{RST}");
        Hit::named(word).map_or(shown.clone(), |hit| touch(hit, &shown))
    };
    text.split(sep).map(pair).collect::<Vec<_>>().join(&format!("{what}{sep}{RST}"))
}

/// Where a target is on screen: a row and its columns from `from` up to `to`.
#[derive(Clone, Copy, Debug)]
pub(super) struct Spot {
    pub(super) hit: Hit,
    pub(super) y: usize,
    pub(super) from: usize,
    pub(super) to: usize,
}

/// Takes the marks out of `rows` and returns the targets, inner ones after the ones around them.
pub(super) fn lift(rows: &mut [String]) -> Vec<Spot> {
    let mut spots: Vec<Spot> = vec![];
    for (y, row) in rows.iter_mut().enumerate() {
        if !row.contains('z') {
            continue;
        }
        let mut out = String::new();
        let mut open: Vec<Option<usize>> = vec![];
        let (mut i, mut x, mut kept) = (0, 0, 0);
        while let Some(c) = row[i..].chars().next() {
            if c != '\x1b' {
                (i, x) = (i + c.len_utf8(), x + cw(c));
                continue;
            }
            let end = i + ansi_seq_len(row.as_bytes(), i);
            if let Some(params) = row[i..end].strip_prefix("\x1b[").and_then(|s| s.strip_suffix('z')) {
                out.push_str(&row[kept..i]);
                kept = end;
                if params.is_empty() {
                    if let Some(at) = open.pop().flatten() {
                        spots[at].to = x;
                    }
                } else {
                    let hit = Hit::parse(params);
                    open.push(hit.map(|_| spots.len()));
                    spots.extend(hit.map(|hit| Spot { hit, y, from: x, to: usize::MAX }));
                }
            }
            i = end;
        }
        if kept > 0 {
            out.push_str(&row[kept..]);
            *row = out;
        }
    }
    spots
}

/// The text of a transcript row between two columns, each character with its own, without what is
/// marked as decoration.
pub(super) fn picked(row: &str, from: usize, to: usize) -> Vec<(usize, char)> {
    let (mut out, mut i, mut x, mut skip) = (vec![], 0, 0, false);
    while let Some(c) = row[i..].chars().next() {
        if c == '\x1b' {
            let end = i + ansi_seq_len(row.as_bytes(), i);
            match &row[i..end] {
                ASIDE => skip = true,
                END => skip = false,
                _ => {}
            }
            i = end;
            continue;
        }
        if !skip && (from..to).contains(&x) {
            out.push((x, c));
        }
        (i, x) = (i + c.len_utf8(), x + cw(c));
    }
    out
}

/// The first and last column of the word at column `x`; paths and names count as one word.
fn word_at(row: &str, x: usize) -> Option<(usize, usize)> {
    let mut cells = vec![];
    for c in strip_ansi(row).chars() {
        cells.extend(std::iter::repeat_n(c, cw(c)));
    }
    let part = |i: usize| cells.get(i).is_some_and(|&c| is_word_char(c) || matches!(c, '-' | '.' | '/' | ':' | '@' | '~'));
    if !part(x) {
        return None;
    }
    let from = (0..=x).rev().take_while(|&i| part(i)).last()?;
    let to = (x..).take_while(|&i| part(i)).last()?;
    // The dot of a sentence isn't part of its last word.
    let to = (x..=to).rev().find(|&i| i == x || !matches!(cells[i], '.' | ':'))?;
    Some((from, to))
}

/// The mouse as of its last event, and what it can reach.
#[derive(Default)]
pub(super) struct Pointer {
    /// Column and row, until typing or another window takes over.
    pub(super) at: Option<(usize, usize)>,
    moved: Option<Instant>,
    pub(super) spots: Vec<Spot>,
    /// What the button went down on.
    down: Option<Hit>,
    /// How far into the scrollbar's thumb it was grabbed.
    grab: Option<usize>,
    /// The last click on plain text, for telling a double one.
    clicked: Option<(Instant, (usize, usize))>,
}

impl Pointer {
    fn to(&mut self, at: (usize, usize)) {
        (self.at, self.moved) = (Some(at), Some(Instant::now()));
    }

    fn under(&self, (x, y): (usize, usize)) -> Option<Spot> {
        self.spots.iter().rev().find(|s| s.y == y && (s.from..s.to).contains(&x)).copied()
    }

    /// The target to light up. An entry's first row stands for all of it.
    fn hover(&self) -> Option<Spot> {
        let spot = self.under(self.at?)?;
        match spot.hit {
            Hit::Item(_) => self.spots.iter().find(|s| s.hit == spot.hit).copied(),
            _ => Some(spot),
        }
    }

    /// How bright the light around the pointer is, from 1 down to 0.
    fn heat(&self) -> f64 {
        let Some(t) = self.at.and(self.moved).map(|t| t.elapsed()) else { return 0.0 };
        1.0 - (t.saturating_sub(REST).as_secs_f64() / DIM_OUT.as_secs_f64()).min(1.0)
    }

    /// When the light next changes by itself.
    pub(super) fn wake(&self) -> Option<Duration> {
        let t = self.at.and(self.moved)?.elapsed();
        (t < REST + DIM_OUT).then(|| (REST.saturating_sub(t)).max(Duration::from_millis(40)))
    }

    /// Keeps targets on their entries when `shift` moves those down.
    pub(super) fn moved_down(&mut self, shift: impl Fn(&mut usize)) {
        for hit in self.spots.iter_mut().map(|s| &mut s.hit).chain(&mut self.down) {
            if let Hit::Item(i) = hit {
                shift(i);
            }
        }
    }
}

/// Characters that draw frames, rules and scrollbars.
fn is_frame(c: char) -> bool {
    matches!(c, '─' | '━' | '│' | '┃' | '╭' | '╮' | '╰' | '╯' | '├' | '┤' | '┬' | '┴' | '┼' | '╸')
}

impl Ui {
    pub(super) fn on_mouse(&mut self, m: MouseEvent) -> Pace {
        let at = (m.column as usize, m.row as usize);
        match m.kind {
            MouseEventKind::Moved => {
                // Windows repeats these all the time.
                if self.pointer.at == Some(at) {
                    return Pace::Still;
                }
                self.pointer.to(at);
                self.touched = Instant::now();
                return Pace::Soon;
            }
            MouseEventKind::Down(MouseButton::Left) => self.press(at),
            MouseEventKind::Drag(MouseButton::Left) => {
                self.drag(at);
                return Pace::Soon;
            }
            MouseEventKind::Up(MouseButton::Left) => self.release(at),
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                self.wheel(at, m.kind == MouseEventKind::ScrollUp);
                return Pace::Soon;
            }
            _ => return Pace::Still,
        }
        Pace::Now
    }

    fn press(&mut self, at: (usize, usize)) {
        self.focus(true);
        self.pointer.to(at);
        let hit = self.pointer.under(at).map(|s| s.hit);
        self.pointer.down = hit;
        self.select = None;
        let v = self.view_map;
        match hit {
            Some(Hit::Bar) => self.grab_bar(at.1),
            Some(Hit::Composer) => self.place_caret(at),
            // Drag to select transcript text; it's copied on release.
            Some(Hit::Item(_)) | None if (v.top..v.top + v.rows).contains(&at.1) && at.0 < v.width => {
                let p = self.point(at.0, at.1);
                self.select = Some(Select { anchor: p, head: p, dragging: true });
            }
            _ => {}
        }
    }

    /// Where the mouse is held past an edge of the transcript while selecting, if that still scrolls.
    pub(super) fn pulling(&self) -> Option<(usize, usize)> {
        let at = self.pointer.at.filter(|_| self.select.is_some_and(|s| s.dragging))?;
        let v = self.view_map;
        (at.1 < v.top && self.scroll < self.scroll_max || at.1 >= v.top + v.rows && self.scroll > 0).then_some(at)
    }

    pub(super) fn drag(&mut self, at: (usize, usize)) {
        self.pointer.to(at);
        if let Some(grab) = self.pointer.grab {
            return self.drag_bar(at.1, grab);
        }
        if !self.select.is_some_and(|s| s.dragging) {
            return;
        }
        // Past the top or bottom edge: scroll so the selection can grow.
        let v = self.view_map;
        if at.1 < v.top {
            self.scroll = (self.scroll + 1).min(self.scroll_max);
        } else if at.1 >= v.top + v.rows {
            self.scroll = self.scroll.saturating_sub(1);
        }
        let p = self.point(at.0, at.1);
        if let Some(s) = &mut self.select {
            s.head = p;
        }
    }

    fn release(&mut self, at: (usize, usize)) {
        self.pointer.grab = None;
        let down = self.pointer.down.take();
        if let Some(s) = self.select.filter(|s| s.dragging) {
            self.select = None;
            if s.anchor != s.head || s.anchor != self.point(at.0, at.1) {
                return self.finish_select(s);
            }
        }
        match (down, self.pointer.under(at).map(|s| s.hit)) {
            (Some(a), Some(b)) if a == b => self.click(a, at),
            (None, None) => {
                let again = self.pointer.clicked.take().is_some_and(|(t, was)| was == at && t.elapsed() < DOUBLE_CLICK);
                if !again {
                    self.pointer.clicked = Some((Instant::now(), at));
                    return;
                }
                // Twice on the same word selects it.
                let v = self.view_map;
                if !(v.top..v.top + v.rows).contains(&at.1) {
                    return;
                }
                let (n, x) = self.point(at.0, at.1);
                let word = self.items.iter().flat_map(|it| &it.lines).nth(n).and_then(|row| word_at(row, x));
                if let Some((from, to)) = word {
                    self.finish_select(Select { anchor: (n, from), head: (n, to), dragging: true });
                }
            }
            _ => {}
        }
    }

    /// Copies what is selected and keeps it highlighted until the next key.
    fn finish_select(&mut self, s: Select) {
        let text = self.selected_text(s);
        if !text.is_empty() {
            self.select = Some(Select { dragging: false, ..s });
            self.copy(&text, "selection");
        }
    }

    fn click(&mut self, hit: Hit, at: (usize, usize)) {
        let press = |ui: &mut Ui, code| ui.on_key(KeyEvent::new(code, KeyModifiers::NONE));
        match hit {
            Hit::Key(i) => self.on_key(KeyEvent::new(PRESS[i].1, PRESS[i].2)),
            Hit::Draft(_) if self.asking() => {}
            Hit::Draft(i) if self.input.is_empty() => self.set_input(DRAFTS[i].1),
            Hit::Draft(_) => self.show_toast("send or clear your draft first", true),
            Hit::Menu(i) => {
                self.sel = i;
                press(self, KeyCode::Enter);
            }
            Hit::Row(i) => self.click_row(i),
            Hit::Choice(i) if self.leaving.is_some() => {
                self.leaving.iter_mut().for_each(|e| e.sel = i);
                press(self, KeyCode::Enter);
            }
            Hit::Choice(i) => {
                let Some(ask) = &mut self.ask else { return };
                let early = ask.shown_at.elapsed() < ASK_ENTER_GUARD;
                ask.sel = i;
                // A dangerous yes takes the `y` key.
                if !early && (i == 2 || ask.req.danger.is_none()) {
                    press(self, KeyCode::Enter);
                }
            }
            Hit::Answer(i) => {
                let Some(rp) = &mut self.reply else { return };
                rp.pick(i);
                if !rp.own() {
                    press(self, KeyCode::Enter);
                }
            }
            Hit::Item(i) => {
                let row = at.1.saturating_sub(self.view_map.top);
                self.hold = self.view_rows.get(row).copied().flatten().map(|(_, line)| (i, line, row));
                self.fold(i);
            }
            Hit::Bottom => self.scroll_to(0),
            Hit::Atom => self.spin.kick(),
            Hit::Mic => self.voice_key(),
            Hit::Composer | Hit::Bar => {}
        }
    }

    /// Folds or unfolds one entry, or all the calls of a group.
    fn fold(&mut self, i: usize) {
        let grouped = |it: &&Item| matches!(it.kind, Kind::Tool { grouped: true, .. });
        let Some(it) = self.items.get(i) else { return };
        let calls = if matches!(it.kind, Kind::Group { .. }) { self.items[i + 1..].iter().take_while(grouped).count() } else { 0 };
        let all = self.expand_tools;
        let flipped = if calls > 0 {
            let open = self.items[i + 1..=i + calls].iter().all(|it| it.flipped ^ all);
            open ^ !all
        } else {
            !it.flipped
        };
        for it in &mut self.items[i..=i + calls] {
            it.flipped = flipped;
            it.invalidate();
        }
    }

    fn wheel(&mut self, at: (usize, usize), up: bool) {
        self.pointer.to(at);
        self.touched = Instant::now();
        let step = if up { KeyCode::Up } else { KeyCode::Down };
        let hit = self.pointer.under(at).map(|s| s.hit);
        if self.panel.is_some() {
            let list = self.pointer.spots.iter().any(|s| matches!(s.hit, Hit::Row(_)));
            for _ in 0..if list { 1 } else { 3 } {
                self.panel_key(KeyEvent::new(step, KeyModifiers::NONE));
            }
        } else if let Some(ask) = self.ask.as_mut().filter(|_| at.1 >= self.view_map.top + self.view_map.rows) {
            ask.scroll = if up { ask.scroll.saturating_sub(3) } else { ask.scroll.saturating_add(3) };
        } else if let Some(rp) = self.reply.as_mut().filter(|_| self.leaving.is_none() && at.1 >= self.view_map.top + self.view_map.rows) {
            if let Some(Hit::Answer(_)) = hit { rp.step(up) } else { rp.scroll(up, 3) }
        } else if let Some(Hit::Menu(_)) = hit {
            let last = self.menu().len().saturating_sub(1);
            self.sel = if up { self.sel.saturating_sub(1) } else { (self.sel + 1).min(last) };
        } else {
            self.scroll_by(if up { 3 } else { -3 });
        }
    }

    /// Moves the caret to the click, whole pastes at a time.
    fn place_caret(&mut self, (x, y): (usize, usize)) {
        let (top, first, w) = self.composer;
        let target = (first + y.saturating_sub(top), x.saturating_sub(4));
        // The caret moves down and right with its place in the text, so its place can be searched for.
        let (mut lo, mut hi) = (0, self.input.len());
        while lo < hi {
            let mid = (lo + hi).div_ceil(2);
            let (_, row, col) = wrap_input_chips(&self.input, mid, w, &self.pastes, &self.images);
            if (row, col) <= target { lo = mid } else { hi = mid - 1 }
        }
        for chip in chip_catalog(&self.pastes, &self.images) {
            let n = chip.token.len();
            let inside = (lo.saturating_sub(n - 1)..lo).find(|&i| self.input[i..].starts_with(&chip.token));
            lo = inside.map_or(lo, |i| i + n);
        }
        self.cur = lo;
    }

    /// Scrolls so that `to` rows are hidden below, gliding there.
    pub(super) fn scroll_to(&mut self, to: usize) {
        let shown = self.scroll as f64 + self.glide;
        self.scroll = to.min(self.scroll_max);
        let far = 2.0 * self.last_h as f64;
        self.glide = if self.reduced_motion { 0.0 } else { (shown - self.scroll as f64).clamp(-far, far) };
    }

    pub(super) fn scroll_by(&mut self, up: isize) {
        self.scroll_to(self.scroll.saturating_add_signed(up));
    }

    /// The scrollbar's thumb: its first row and length.
    fn bar_thumb(&self) -> Option<(usize, usize)> {
        let v = self.view_map;
        thumb_span(v.rows, v.start, v.rows + self.scroll_max)
    }

    fn grab_bar(&mut self, y: usize) {
        let Some((at, size)) = self.bar_thumb() else { return };
        let row = y.saturating_sub(self.view_map.top);
        // Beside the thumb, its middle jumps to the pointer.
        let grab = row.checked_sub(at).filter(|g| *g < size).unwrap_or(size / 2);
        self.pointer.grab = Some(grab);
        self.drag_bar(y, grab);
    }

    fn drag_bar(&mut self, y: usize, grab: usize) {
        let Some((at, size)) = self.bar_thumb() else { return };
        let room = (self.view_map.rows - size).max(1);
        let to = y.saturating_sub(self.view_map.top + grab).min(room);
        if to != at {
            self.scroll = self.scroll_max - (to * self.scroll_max + room / 2) / room;
            self.glide = 0.0;
        }
    }

    /// The scrollbar beside view row `y`: brighter once scrolled away from the end or pointed at.
    pub(super) fn bar_cell(&self, y: usize) -> String {
        let lit = self.bar_thumb().is_some_and(|(at, size)| (at..at + size).contains(&y));
        let near = self.pointer.grab.is_some() || self.pointer.at.and_then(|at| self.pointer.under(at)).is_some_and(|s| s.hit == Hit::Bar);
        let tone = if near { hot(0.3) } else { dim(if self.scroll > 0 { 0.4 } else { 0.72 }) };
        touch(Hit::Bar, &if lit { format!("{}┃{RST}", fg_rgb(tone)) } else { " ".into() })
    }

    /// Lets the keyboard have the screen again: the pointer's light goes out.
    pub(super) fn focus(&mut self, on: bool) {
        self.focused = on;
        self.touched = Instant::now();
        if !on {
            self.pointer.at = None;
        }
    }

    /// Notes a character that was just typed, so that it glows for a moment; other edits end the glow.
    pub(super) fn strike(&mut self, was: (usize, usize)) {
        if (self.input.len(), self.cur) == (was.0 + 1, was.1 + 1) {
            self.typed.retain(|t| t.elapsed() < STRUCK);
            self.typed.push(Instant::now());
        } else {
            self.typed.clear();
        }
    }

    /// Whether `shine` is still changing the picture.
    pub(super) fn shining(&self) -> bool {
        let fresh = |t: &Option<Instant>, d: Duration| t.is_some_and(|t| t.elapsed() < d);
        self.typed.last().is_some_and(|t| t.elapsed() < STRUCK)
            || fresh(&self.revealed_at, COOL)
            || self.view_rows.iter().flatten().any(|(item, _)| self.items.get(*item).is_some_and(|it| fresh(&it.born, APPEAR)))
    }

    /// Lays the light over a finished frame: the selection, what's under the pointer, frames near
    /// it, characters just typed, entries that just appeared and the end of streaming text.
    pub(super) fn shine(&self, rows: &mut [String], (cx, cy): (u16, u16)) {
        let colour = color_enabled();
        let hover = self.pointer.hover().filter(|s| !matches!(s.hit, Hit::Composer | Hit::Bar | Hit::Atom));
        let heat = if colour { self.pointer.heat() } else { 0.0 };
        let (mx, my) = self.pointer.at.unwrap_or_default();
        let v = self.view_map;
        let typed = if colour { self.struck(cx as usize) } else { vec![] };
        let tail = if colour { self.tail() } else { None };
        for (y, row) in rows.iter_mut().enumerate() {
            let line = y.checked_sub(v.top).filter(|r| *r < v.rows);
            let marked = line.map_or(vec![], |r| self.marked(r));
            let over = hover.filter(|s| s.y == y);
            let lamp = heat > 0.0 && y.abs_diff(my) <= 6;
            let entry = line.and_then(|r| *self.view_rows.get(r)?);
            let born = entry.and_then(|(item, _)| self.items.get(item)?.born).filter(|_| colour && !self.reduced_motion);
            let veil = born.map_or(0.0, |t| 1.0 - t.elapsed().as_secs_f64() / APPEAR.as_secs_f64()).max(0.0);
            // How many streamed characters come after the end of this row.
            let after = tail.and_then(|(item, last, end, _)| match entry? {
                (i, l) if i == item && l == last => Some(0),
                (i, l) if i == item && l + 1 == last => Some(end),
                _ => None,
            });
            let struck = y == cy as usize && !typed.is_empty();
            if marked.is_empty() && over.is_none() && !lamp && veil <= 0.0 && after.is_none() && !struck {
                continue;
            }
            let len = vis(row);
            let down = over.is_some_and(|s| self.pointer.down == Some(s.hit));
            *row = restyle(row, |x, c, st| {
                if let Some(t) = after.filter(|_| x < v.width) {
                    let d = (t + len.saturating_sub(x)) as f64;
                    let now = tail.map_or(0.0, |t| t.3);
                    st.warm(hot(0.55), ((-d / 9.0).exp() * now * 12.0).round() / 12.0);
                }
                if let Some((_, h)) = typed.iter().find(|t| struck && t.0 == x) {
                    st.warm(hot(0.75), *h);
                }
                if lamp && is_frame(c) {
                    let (dx, dy) = (x.abs_diff(mx) as f64 / 2.0, y.abs_diff(my) as f64);
                    st.warm(hot(0.35), ((-(dx * dx + dy * dy) / 9.0).exp() * heat * 12.0).round() / 12.0);
                }
                if over.is_some_and(|s| (s.from..s.to).contains(&x)) {
                    if colour {
                        st.wash(glow(), if down { 0.3 } else { 0.15 });
                        st.warm(WHITE, 0.35);
                    } else {
                        st.underline();
                    }
                }
                if marked.binary_search(&x).is_ok() {
                    if colour { st.wash(glow(), 0.38) } else { st.reverse() }
                }
                if veil > 0.0 && x < v.width {
                    st.veil(NIGHT, (veil * 8.0).round() / 8.0);
                }
            });
        }
    }

    /// The selected columns of view row `r`: the text that is copied.
    fn marked(&self, r: usize) -> Vec<usize> {
        let (from, to) = self.select.map_or((0, 0), |s| s.columns(self.view_map.start + r));
        let row = self.view_rows.get(r).copied().flatten().filter(|_| from < to);
        let row = row.and_then(|(item, line)| self.items.get(item)?.lines.get(line));
        row.map_or(vec![], |row| picked(row, from, to).into_iter().map(|(x, _)| x).collect())
    }

    /// The columns of the characters just typed and how much they still glow.
    fn struck(&self, caret: usize) -> Vec<(usize, f64)> {
        let mut x = caret;
        let mut out = vec![];
        for (t, c) in self.typed.iter().rev().zip(self.input[..self.cur].iter().rev()) {
            let left = 1.0 - t.elapsed().as_secs_f64() / STRUCK.as_secs_f64();
            let Some(at) = x.checked_sub(cw(*c)).filter(|at| *at >= 4 && left > 0.0) else { break };
            x = at;
            out.push((x, left));
        }
        out
    }

    /// The end of the text that is streaming in: its entry, its last row, that row's width, and its heat.
    fn tail(&self) -> Option<(usize, usize, usize, f64)> {
        let heat = 1.0 - self.revealed_at?.elapsed().as_secs_f64() / COOL.as_secs_f64();
        let item = self.items.len().checked_sub(1)?;
        let it = &self.items[item];
        let last = it.lines.len().checked_sub(1)?;
        let streams = matches!(it.kind, Kind::Text(_) | Kind::Think { end: None, .. });
        (streams && heat > 0.0 && !self.reduced_motion).then(|| (item, last, vis(&it.lines[last]), heat))
    }
}

/// The welcome atom's clock: it slows to a stop when nobody is there and a click speeds it up.
pub(super) struct Spin {
    /// Seconds ahead of the time since the start (behind it, after a stop).
    pub(super) ahead: f64,
    speed: f64,
    kick: f64,
    at: Instant,
    /// How far it leans towards the pointer, sideways and down.
    pub(super) lean: (f64, f64),
}

impl Spin {
    pub(super) fn new() -> Self {
        Spin { ahead: 0.0, speed: 1.0, kick: 0.0, at: Instant::now(), lean: (0.0, 0.0) }
    }

    fn kick(&mut self) {
        self.kick = (self.kick + 5.0).min(12.0);
    }

    /// Moves the clock on; `pull` is where the pointer is, from -1 to 1 each way.
    pub(super) fn turn(&mut self, attended: bool, pull: (f64, f64)) {
        let dt = self.at.elapsed().as_secs_f64();
        self.at = Instant::now();
        self.ahead += (self.speed - 1.0) * dt;
        // Nothing moved during a pause, so what follows it eases in.
        let dt = dt.min(0.05);
        self.kick *= (-dt / 0.8).exp();
        let ease = |now: &mut f64, to: f64, t: f64| *now += (to - *now) * (1.0 - (-dt / t).exp());
        ease(&mut self.speed, if attended { 1.0 + self.kick } else { 0.0 }, 0.18);
        ease(&mut self.lean.0, pull.0, 0.22);
        ease(&mut self.lean.1, pull.1, 0.22);
        if !attended && self.speed < 0.02 {
            self.speed = 0.0;
        }
    }

    pub(super) fn moving(&self) -> bool {
        self.speed > 0.0
    }
}
