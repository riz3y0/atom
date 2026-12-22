//! The light of the interface. Atoms emit in their own colours, so every accent on screen
//! comes from the running model's; the painter sends the terminal only the cells that changed.
use super::*;
use std::cell::Cell;

pub(super) type Rgb = (u8, u8, u8);

pub(super) const NIGHT: Rgb = (14, 15, 21);
pub(super) const WHITE: Rgb = (250, 250, 255);
/// How long the interface takes to change colour with the model.
pub(super) const FADE: Duration = Duration::from_millis(700);
/// The ripple along the context rail when a turn ends.
pub(super) const RIPPLE: Duration = Duration::from_millis(750);

thread_local!(static GLOW: Cell<Rgb> = const { Cell::new((202, 186, 221)) });

pub(super) fn glow() -> Rgb {
    GLOW.get()
}

pub(super) fn set_glow(rgb: Rgb) {
    GLOW.set(rgb);
}

/// The glow, darkened towards the background.
pub(super) fn dim(t: f64) -> Rgb {
    lerp_rgb(glow(), NIGHT, t)
}

/// The glow, heated towards white.
pub(super) fn hot(t: f64) -> Rgb {
    lerp_rgb(glow(), WHITE, t)
}

/// The colour a model glows in: its family's, or one derived from its name.
pub(super) fn model_glow(model: &str) -> Rgb {
    const FAMILIES: [(&[&str], Rgb); 11] = [
        (&["claude", "opus", "sonnet", "haiku", "fable"], (240, 150, 104)),
        (&["gemini", "gemma"], (112, 164, 255)),
        (&["deepseek"], (112, 128, 255)),
        (&["qwen", "qwq"], (176, 132, 255)),
        (&["kimi", "moonshot"], (96, 214, 240)),
        (&["glm", "zhipu"], (84, 208, 190)),
        (&["grok"], (196, 208, 232)),
        (&["llama"], (92, 178, 255)),
        (&["mistral", "codestral", "devstral", "magistral"], (255, 184, 82)),
        (&["minimax"], (255, 120, 150)),
        (&["gpt", "codex", "o1", "o3", "o4"], (98, 220, 172)),
    ];
    let name = model.rsplit(['/', ':']).next().unwrap_or(model).to_lowercase();
    if let Some((_, rgb)) = FAMILIES.iter().find(|(keys, _)| keys.iter().any(|k| name.contains(k))) {
        return *rgb;
    }
    let family = name.split(|c: char| !c.is_alphabetic()).next().unwrap_or("");
    let hash = family.bytes().fold(2_166_136_261u32, |h, b| (h ^ u32::from(b)).wrapping_mul(16_777_619));
    let hue = f64::from(hash % 360) / 60.0;
    let part = |shift: f64| {
        let k = (shift + hue) % 6.0;
        (255.0 - 135.0 * k.min(4.0 - k).clamp(0.0, 1.0)) as u8
    };
    (part(5.0), part(3.0), part(1.0))
}

/// The accent colours in styled text are placeholders; the glow fills them in on the way to the screen,
/// so finished transcript rows change colour with the model without being rendered again.
pub(super) fn tints() -> [(&'static str, String); 6] {
    let bg = |rgb: Rgb| format!("\x1b[48;2;{};{};{}m", rgb.0, rgb.1, rgb.2);
    [
        (ACCENT, fg_rgb(glow())),
        (VIOLET, fg_rgb(hot(0.18))),
        (VIOLET_DEEP, fg_rgb(dim(0.4))),
        (BG_SELECT, bg(dim(0.74))),
        (BG_VELVET, bg(dim(0.91))),
        (BG_CARD_HDR, bg(dim(0.84))),
    ]
}

pub(super) fn tint(row: &str, tints: &[(&str, String)]) -> String {
    let mut out = String::with_capacity(row.len() + 32);
    let mut rest = row;
    while let Some(at) = rest.find('\x1b') {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        match tints.iter().find(|(from, _)| rest.starts_with(from)) {
            Some((from, to)) => {
                out.push_str(to);
                rest = &rest[from.len()..];
            }
            None => {
                out.push('\x1b');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// The background of a row the selection has just left, fading as `p` goes from 0 to 1.
pub(super) fn trail(p: f64) -> String {
    let (r, g, b) = dim(0.74 + 0.26 * p.clamp(0.0, 1.0));
    format!("\x1b[48;2;{r};{g};{b}m")
}

/// `row` cut or padded to exactly `w` columns on one unbroken background.
pub(super) fn bar(bg: &str, row: &str, w: usize) -> String {
    let row = trunc_styled(row, w);
    let pad = " ".repeat(w.saturating_sub(vis(&row)));
    format!("{bg}{}{pad}{RST}", row.replace(RST, &format!("{RST}{bg}")))
}

/// The top edge of a frame, with a title on the left and a note on the right when it fits.
pub(super) fn frame_top(w: usize, title: &str, note: &str) -> String {
    let inner = w.saturating_sub(3);
    let title = trunc_styled(title, inner.saturating_sub(2));
    let title_w = vis(&title) + 2;
    let note_w = if note.is_empty() || title_w + vis(note) + 4 > inner { 0 } else { vis(note) + 3 };
    let note = if note_w == 0 { String::new() } else { format!(" {PLUM_MUTED}{note}{RST}{VIOLET} ─") };
    format!("{VIOLET}╭─ {title}{RST}{VIOLET} {}{note}╮{RST}", "─".repeat(inner.saturating_sub(title_w + note_w)))
}

/// A row between a frame's sides; `lit` marks the scrollbar's thumb on the right one.
pub(super) fn frame_row(row: &str, w: usize, lit: bool) -> String {
    let right = if lit { format!("{ACCENT}┃") } else { format!("{VIOLET}│") };
    format!("{VIOLET}│{RST}{}{right}{RST}", bar("", row, w.saturating_sub(2)))
}

/// Whether visible row `i` lies on the scrollbar's thumb.
pub(super) fn thumb(i: usize, shown: usize, first: usize, total: usize) -> bool {
    if total <= shown || shown == 0 {
        return false;
    }
    let size = (shown * shown / total).max(1);
    let at = (first * (shown - size)).div_ceil(total - shown);
    (at..at + size).contains(&i)
}

/// `text` in the `base` style with the first match of the lowercase `query` picked out.
fn mark(text: &str, query: &str, base: &str) -> String {
    let at = if query.is_empty() { None } else { text.to_ascii_lowercase().find(query) };
    let Some(at) = at else { return format!("{base}{text}{RST}") };
    let (a, rest) = text.split_at(at);
    let (hit, b) = rest.split_at(query.len());
    format!("{base}{a}{ACCENT}{BOLD}{UNDER}{hit}{RST}{base}{b}{RST}")
}

/// One choice in a list: a name column of `lw`, its description and a tag at the right.
#[allow(clippy::too_many_arguments)]
pub(super) fn pick_row(label: &str, desc: &str, tag: &str, lw: usize, w: usize, selected: bool, query: &str, tone: &str) -> String {
    let label = trunc(label, lw);
    let gap = " ".repeat(lw.saturating_sub(vis(&label)));
    let tag = if w < 50 { "" } else { tag };
    let room = w.saturating_sub(lw + 6 + if tag.is_empty() { 0 } else { vis(tag) + 2 });
    let desc = if room < 6 { String::new() } else { trunc(desc, room) };
    let lead = if selected { format!(" {ACCENT}{BOLD}❯{RST} ") } else { "   ".into() };
    let base = if selected { format!("{tone}{BOLD}") } else { tone.to_string() };
    let mut row = format!("{lead}{}{gap}  {}", mark(&label, query, &base), mark(&desc, query, PLUM_MUTED));
    if !tag.is_empty() {
        let pad = " ".repeat(w.saturating_sub(vis(&row) + vis(tag) + 1));
        row += &format!("{pad}{PLUM_FAINT}{tag}{RST}");
    }
    row
}

/// Text whose neighbouring characters share colour codes.
#[derive(Default)]
pub(super) struct Ink {
    out: String,
    last: Option<(Rgb, bool)>,
}

impl Ink {
    pub(super) fn put(&mut self, ch: char, rgb: Rgb, bold: bool) {
        if ch != ' ' && self.last != Some((rgb, bold)) {
            if self.last.is_some_and(|(_, b)| b && !bold) {
                self.out.push_str(RST);
            }
            if bold && !self.last.is_some_and(|(_, b)| b) {
                self.out.push_str(BOLD);
            }
            self.out.push_str(&fg_rgb(rgb));
            self.last = Some((rgb, bold));
        }
        self.out.push(ch);
    }

    pub(super) fn raw(&mut self, styled: &str) {
        self.out.push_str(styled);
        self.last = None;
    }

    pub(super) fn done(mut self) -> String {
        self.out.push_str(RST);
        self.out
    }
}

/// A three-cell atom: one electron and its trail around a nucleus.
pub(super) fn mini_atom(ms: u128) -> String {
    const BIT: [[u8; 4]; 2] = [[0x01, 0x02, 0x04, 0x40], [0x08, 0x10, 0x20, 0x80]];
    let mut cells = [0u8; 3];
    let mut dot = |x: usize, y: usize| cells[x / 2] |= BIT[x % 2][y];
    for (x, y) in [(2, 1), (3, 1), (2, 2), (3, 2)] {
        dot(x, y);
    }
    let head = if still() { 0.0 } else { ms as f64 / 130.0 };
    for step in 0..6 {
        let a = head - f64::from(step) * 0.34;
        dot((2.5 + 2.5 * a.cos()).round() as usize, (1.5 + 1.5 * a.sin()).round() as usize);
    }
    let mut ink = Ink::default();
    for (i, bits) in cells.into_iter().enumerate() {
        let ch = char::from_u32(0x2800 + u32::from(bits)).unwrap_or(' ');
        ink.put(ch, if i == 1 { hot(0.55) } else { glow() }, i == 1);
    }
    ink.done()
}

/// Text that resolves out of noise from left to right as `p` goes from 0 to 1.
pub(super) fn decode(text: &str, p: f64) -> String {
    const NOISE: [char; 8] = ['▖', '▗', '▘', '▝', '▚', '▞', '·', '░'];
    let n = text.chars().count() as f64;
    let mix = |(i, c): (usize, char)| {
        let settled = i as f64 <= p * (n + 6.0) - 6.0 || p >= 1.0 || c == ' ' || cw(c) != 1;
        if settled { c } else { NOISE[(i * 7 + (p * 60.0) as usize * 5) % NOISE.len()] }
    };
    text.chars().enumerate().map(mix).collect()
}

/// The rule under the header is the context gauge; a finished turn sends a ripple along it.
pub(super) fn context_rail(w: usize, used: f64, ripple: Option<f64>) -> String {
    let filled = (used.clamp(0.0, 1.0) * w as f64).round() as usize;
    let full = if used >= 0.8 { (231, 120, 120) } else if used >= 0.6 { (232, 196, 120) } else { glow() };
    let mut ink = Ink::default();
    for x in 0..w {
        let (ch, base) = if x < filled {
            ('━', lerp_rgb(dim(0.6), full, (x + 1) as f64 / filled as f64))
        } else {
            ('─', (52, 55, 68))
        };
        let heat = ripple.map_or(0.0, |p| {
            let off = (x as f64 / w.max(2) as f64 - 0.5).abs() * 2.0 - ease_out_cubic(p) * 1.15;
            (-(off / 0.09).powi(2)).exp() * (1.0 - p * 0.6)
        });
        ink.put(ch, lerp_rgb(base, hot(0.7), (heat * 12.0).round() / 12.0), false);
    }
    ink.done()
}

/// Closes the composer's rows into a rounded frame titled `label`. With `secs`, two electrons
/// orbit it; otherwise it stays in the `border` colour. Side rows come as `{border}│…{border}│`.
pub(super) fn close_box(rows: &mut Vec<String>, w: usize, border: &str, label: &str, secs: Option<f64>) {
    const TAIL: f64 = 30.0;
    let label_w = vis(label);
    let label = if label_w > 0 && label_w + 6 <= w { label } else { "" };
    let label_w = if label.is_empty() { 0 } else { label_w + 2 };
    let inner = w.saturating_sub(2);
    let Some(secs) = secs.filter(|_| w >= 4) else {
        let title = if label.is_empty() { String::new() } else { format!(" {label}{border} ") };
        let lead = usize::from(!label.is_empty());
        let rest = "─".repeat(inner.saturating_sub(lead + label_w));
        rows.insert(0, format!("{border}╭{}{title}{rest}╮{RST}", "─".repeat(lead)));
        rows.push(format!("{border}╰{}╯{RST}", "─".repeat(inner)));
        return;
    };
    // A side cell is about as tall as two cells are wide, so it counts twice.
    let side = 2 * rows.len();
    let around = (2 * (w + side)) as f64;
    let cell = |at: usize, ch: char| {
        let behind = |head: f64| (head - at as f64).rem_euclid(around);
        let near = behind(secs * 62.0).min(behind(secs * 62.0 + around / 2.0));
        let heat = (1.0 - near / TAIL).max(0.0).powi(2);
        let on_side = ch == '│';
        let head = near < if on_side { 2.0 } else { 1.0 };
        (if head { '●' } else { ch }, lerp_rgb(dim(0.62), hot(0.6), (heat * 16.0).round() / 16.0))
    };
    let mut top = Ink::default();
    for x in 0..w {
        if label_w > 0 && (2..2 + label_w).contains(&x) {
            if x == 2 {
                top.raw(&format!(" {label}{RST} "));
            }
            continue;
        }
        let (ch, rgb) = cell(x, if x == 0 { '╭' } else if x + 1 == w { '╮' } else { '─' });
        top.put(ch, rgb, false);
    }
    let edge = format!("{border}│");
    let end = format!("{border}│{RST}");
    for (y, row) in rows.iter_mut().enumerate() {
        let Some(body) = row.strip_prefix(&edge).and_then(|r| r.strip_suffix(&end)) else { continue };
        let ((l, lc), (r, rc)) = (cell(2 * (w + side) - 2 * (y + 1), '│'), cell(w + 2 * y, '│'));
        *row = format!("{}{l}{body}{}{r}{RST}", fg_rgb(lc), fg_rgb(rc));
    }
    rows.insert(0, top.done());
    let mut bottom = Ink::default();
    for x in 0..w {
        let (ch, rgb) = cell(w + side + (w - 1 - x), if x == 0 { '╰' } else if x + 1 == w { '╯' } else { '─' });
        bottom.put(ch, rgb, false);
    }
    rows.push(bottom.done());
}

#[derive(Clone, Copy, PartialEq, Eq, Default)]
struct Style {
    /// 0 is the terminal's default; otherwise a tag in the top byte and the colour below it.
    fg: u32,
    bg: u32,
    attr: u16,
}

const RGB_TAG: u32 = 1 << 24;
const INDEX_TAG: u32 = 2 << 24;

impl Style {
    /// Applies the parameters of one `ESC [ … m`; false when it holds something unknown.
    fn apply(&mut self, params: &str) -> bool {
        let mut it = params.split(';').map(|p| if p.is_empty() { Ok(0) } else { p.parse::<u32>() });
        while let Some(p) = it.next() {
            let Ok(p) = p else { return false };
            match p {
                0 => *self = Style::default(),
                1..=9 => self.attr |= 1 << p,
                22 => self.attr &= !(1 << 1 | 1 << 2),
                23..=29 => self.attr &= !(1 << (p - 20)),
                30..=37 | 90..=97 => self.fg = INDEX_TAG | if p < 90 { p - 30 } else { p - 82 },
                40..=47 | 100..=107 => self.bg = INDEX_TAG | if p < 100 { p - 40 } else { p - 92 },
                39 => self.fg = 0,
                49 => self.bg = 0,
                38 | 48 => {
                    let mut next = || it.next().and_then(Result::ok).filter(|v| *v < 256);
                    let color = match next() {
                        Some(2) => match (next(), next(), next()) {
                            (Some(r), Some(g), Some(b)) => RGB_TAG | r << 16 | g << 8 | b,
                            _ => return false,
                        },
                        Some(5) => match next() {
                            Some(i) => INDEX_TAG | i,
                            None => return false,
                        },
                        _ => return false,
                    };
                    *(if p == 38 { &mut self.fg } else { &mut self.bg }) = color;
                }
                _ => return false,
            }
        }
        true
    }

    fn write(self, from: Style, o: &mut Vec<u8>) {
        let mut code = String::from("\x1b[");
        let fresh = self.attr != from.attr || (self.bg == 0 && from.bg != 0) || (self.fg == 0 && from.fg != 0);
        let from = if fresh { Style::default() } else { from };
        if fresh {
            code.push('0');
            for a in 1..=9 {
                if self.attr & (1 << a) != 0 {
                    code.push_str(&format!(";{a}"));
                }
            }
        }
        for (now, was, base) in [(self.fg, from.fg, 38), (self.bg, from.bg, 48)] {
            if now == was {
                continue;
            }
            if !code.ends_with('[') {
                code.push(';');
            }
            if now & RGB_TAG != 0 {
                code.push_str(&format!("{base};2;{};{};{}", now >> 16 & 255, now >> 8 & 255, now & 255));
            } else {
                code.push_str(&format!("{base};5;{}", now & 255));
            }
        }
        code.push('m');
        o.extend_from_slice(code.as_bytes());
    }
}

type Glyph = (char, Style);

/// The row as one entry per column, or None when it holds links, wide or combining characters.
fn cells(row: &str) -> Option<Vec<Glyph>> {
    let mut out = Vec::with_capacity(160);
    let mut st = Style::default();
    let mut rest = row;
    while let Some(c) = rest.chars().next() {
        if c == '\x1b' {
            let body = rest.strip_prefix("\x1b[")?;
            let end = body.find(|c: char| !c.is_ascii_digit() && c != ';')?;
            if body.as_bytes()[end] != b'm' || !st.apply(&body[..end]) {
                return None;
            }
            rest = &body[end + 1..];
            continue;
        }
        if cw(c) != 1 {
            return None;
        }
        // The text colour of a plain blank can't be seen.
        let blank = c == ' ' && st.attr & (1 << 4 | 1 << 7 | 1 << 9) == 0;
        out.push((c, if blank { Style { fg: 0, attr: 0, ..st } } else { st }));
        rest = &rest[c.len_utf8()..];
    }
    Some(out)
}

/// Writes what differs between two versions of a screen row.
pub(super) fn paint_row(o: &mut Vec<u8>, y: u16, old: Option<&str>, new: &str, w: usize) {
    let known = old.and_then(cells);
    let (Some(old), Some(mut now)) = (known, cells(new)) else {
        let _ = queue!(o, cursor::MoveTo(0, y));
        o.extend_from_slice(new.as_bytes());
        o.extend_from_slice(RST.as_bytes());
        // A full-width row leaves the cursor on its last cell; clearing would erase it.
        if vis(new) < w {
            let _ = queue!(o, Clear(ClearType::UntilNewLine));
        }
        return;
    };
    const BLANK: Glyph = (' ', Style { fg: 0, bg: 0, attr: 0 });
    now.resize(now.len().max(old.len()), BLANK);
    let same = |x: usize| old.get(x).unwrap_or(&BLANK) == &now[x];
    let mut pen = Style::default();
    let mut x = 0;
    while x < now.len() {
        if same(x) {
            x += 1;
            continue;
        }
        let _ = queue!(o, cursor::MoveTo(x as u16, y));
        // Jumping the cursor costs more than rewriting a few cells.
        while x < now.len() && (x..(x + 4).min(now.len())).any(|i| !same(i)) {
            let (c, st) = now[x];
            if st != pen {
                st.write(pen, o);
                pen = st;
            }
            o.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes());
            x += 1;
        }
    }
    if pen != Style::default() {
        o.extend_from_slice(RST.as_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What a terminal shows after `bytes`, starting from `row`.
    fn after(row: &[Glyph], bytes: &[u8]) -> Vec<Glyph> {
        let mut screen = row.to_vec();
        let text = std::str::from_utf8(bytes).unwrap();
        let (mut x, mut st, mut rest) = (0, Style::default(), text);
        while let Some(c) = rest.chars().next() {
            if let Some(body) = rest.strip_prefix("\x1b[") {
                let end = body.find(|c: char| c.is_ascii_alphabetic()).unwrap();
                match &body[end..=end] {
                    "H" => x = body[..end].split(';').nth(1).unwrap().parse::<usize>().unwrap() - 1,
                    "m" => assert!(st.apply(&body[..end])),
                    "K" => screen.truncate(x),
                    other => panic!("unexpected {other}"),
                }
                rest = &body[end + 1..];
                continue;
            }
            screen.resize(screen.len().max(x + 1), (' ', Style::default()));
            screen[x] = (c, if c == ' ' { Style { fg: 0, attr: 0, ..st } } else { st });
            x += 1;
            rest = &rest[c.len_utf8()..];
        }
        while screen.last() == Some(&(' ', Style::default())) {
            screen.pop();
        }
        screen
    }

    #[test]
    fn painting_changed_cells_gives_the_same_screen_for_less() {
        let rows = [
            format!("{BOLD}{LAVENDER}model{RST}  {PLUM_MUTED}one two three{RST}"),
            format!("{BOLD}{LAVENDER}model{RST}  {PLUM_MUTED}one TWO three{RST} {BG_SELECT}{GREEN}more {RST}"),
            format!("{UNDER}short{RST}"),
            String::new(),
            gradient_text("a gradient of many colours", 0.2, 0.7),
            shimmer_text("a gradient of many colours", 900, (90, 80, 70), (250, 250, 250)),
        ];
        for old in &rows {
            for new in &rows {
                let mut o = vec![];
                paint_row(&mut o, 3, Some(old), new, 60);
                let mut want = cells(new).unwrap();
                while want.last() == Some(&(' ', Style::default())) {
                    want.pop();
                }
                assert!(after(&cells(old).unwrap(), &o) == want, "{old:?} -> {new:?}: {:?}", String::from_utf8_lossy(&o));
                assert!(old != new || o.is_empty());
            }
        }
        let mut o = vec![];
        paint_row(&mut o, 0, Some(&rows[0]), &rows[0].replace("two", "2wo"), 60);
        assert!(o.len() < 40, "one changed letter took {} bytes", o.len());
        // Rows this can't model cell by cell are written whole.
        let mut o = vec![];
        paint_row(&mut o, 0, Some("日本"), "日本語", 60);
        assert!(String::from_utf8(o).unwrap().contains("日本語"));
    }

    #[test]
    fn the_composer_frame_keeps_its_size_while_electrons_orbit() {
        for secs in [None, Some(0.0), Some(1.3), Some(2.9), Some(7.7)] {
            for w in [4, 20, 80] {
                let side = |s: &str| format!("{VIOLET}│{RST} {s:<0$} {VIOLET}│{RST}", w - 4);
                let mut rows = vec![side(""), side("")];
                close_box(&mut rows, w, VIOLET, "test-model", secs);
                assert_eq!(rows.len(), 4);
                assert!(rows.iter().all(|r| vis(r) == w), "{secs:?} {w}: {rows:?}");
                assert_eq!(strip_ansi(&rows[0]).contains("test-model"), w > 16);
                let electrons = rows.iter().map(|r| strip_ansi(r).matches('●').count()).sum::<usize>();
                assert!(electrons <= 2 && (secs.is_some() || electrons == 0));
            }
        }
    }

    #[test]
    fn models_glow_in_their_family_colour_and_accents_follow() {
        assert_eq!(model_glow("w16:anthropic/claude-haiku-5.5"), model_glow("claude-opus-5-5"));
        assert_ne!(model_glow("gpt-5.5-codex"), model_glow("gemini-3.5-pro"));
        assert_eq!(model_glow("mystery-7b"), model_glow("other:mystery-70b"));
        set_glow((1, 2, 3));
        assert_eq!(tint(&format!("a{ACCENT}b{RST}"), &tints()), format!("a\x1b[38;2;1;2;3mb{RST}"));
        assert_eq!(vis(&mini_atom(640)), 3);
        assert_eq!(decode("atom v1", 1.0), "atom v1");
        assert_eq!(vis(&decode("claude-opus", 0.3)), 11);
        assert_eq!(vis(&context_rail(70, 0.4, Some(0.5))), 70);
    }
}
