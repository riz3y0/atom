//! `/lottery`: a slot machine that picks the next model.
use super::glow::{Ink, NIGHT, Rgb, WHITE, model_glow};
use super::*;
use std::hash::{BuildHasher, Hasher};

/// When each reel stops, and how many rows it turns before that.
const REELS: [(f64, usize); 3] = [(1.5, 34), (2.2, 52), (3.0, 74)];
/// The lever goes down and springs back before the reels are at full speed.
const PULL: f64 = 0.55;
const PARTY: f64 = 2.2;
const NAME_W: usize = 22;

pub(super) struct Lottery {
    /// Every model that can win: full id and context window.
    pool: Vec<(String, Option<u64>)>,
    winner: usize,
    seed: u64,
    start: Instant,
}

fn random() -> u64 {
    // The standard hasher is seeded by the operating system.
    std::collections::hash_map::RandomState::new().build_hasher().finish()
}

/// Models that chat; embeddings, speech, images and the like can't run atom.
fn plays(id: &str) -> bool {
    const OTHER: [&str; 17] = [
        "embed", "whisper", "tts", "audio", "realtime", "transcribe", "speech", "image", "dall-e", "imagen", "moderation", "rerank",
        "guard", "sora", "veo", "ocr", "video",
    ];
    let id = id.to_lowercase();
    !OTHER.iter().any(|w| id.contains(w))
}

fn short(id: &str) -> &str {
    id.rsplit(['/', ':']).next().unwrap_or(id)
}

impl Lottery {
    pub(super) fn new(models: &[(String, Option<u64>)], current: &str, still: bool) -> Option<Self> {
        let pool: Vec<_> = models.iter().filter(|(m, _)| plays(m) && m != current).cloned().collect();
        if pool.is_empty() {
            return None;
        }
        let mut l = Lottery { pool, winner: 0, seed: 0, start: Instant::now() };
        l.spin(still);
        Some(l)
    }

    pub(super) fn spin(&mut self, still: bool) {
        self.seed = random();
        self.winner = (self.seed % self.pool.len() as u64) as usize;
        let now = Instant::now();
        self.start = if still { now.checked_sub(Duration::from_secs(20)).unwrap_or(now) } else { now };
    }

    fn secs(&self) -> f64 {
        self.start.elapsed().as_secs_f64()
    }

    pub(super) fn moving(&self) -> bool {
        self.secs() < REELS[2].0 + PARTY
    }

    /// The model the reels stopped on.
    pub(super) fn won(&self) -> Option<&str> {
        (self.secs() >= REELS[2].0).then(|| self.pool[self.winner].0.as_str())
    }

    /// The model on row `k` of a reel's strip; the reel ends on the winner.
    fn on_reel(&self, reel: usize, k: isize) -> &str {
        let n = self.pool.len() as isize;
        let away = k - REELS[reel].1 as isize;
        let step = if n % 3 == 0 { 1 } else { 3 };
        &self.pool[(self.winner as isize + away * step).rem_euclid(n) as usize].0
    }

    pub(super) fn rows(&self, w: usize, h: usize) -> Vec<String> {
        self.scene(w, h, self.secs())
    }

    fn scene(&self, w: usize, h: usize, t: f64) -> Vec<String> {
        let mut c = Canvas::new(w, h);
        let landed = t >= REELS[2].0;
        let since = t - REELS[2].0;
        let (id, ctx) = &self.pool[self.winner];
        let win = model_glow(id);
        let light = if landed { lerp_rgb(glow::glow(), win, since / 0.5) } else { glow::glow() };

        // Three reels need room; a narrow terminal gets the last one alone.
        let lever = w >= 40;
        let room = w.saturating_sub(if lever { 12 } else { 6 });
        let reels = if room >= 3 * 15 + 2 { 3 } else { 1 };
        let cell = ((room + 1) / reels).saturating_sub(1).clamp(6, NAME_W + 2);
        let inner = reels * (cell + 1) - 1;
        let tall = if h >= 17 { 7 } else if h >= 13 { 5 } else { 3 };
        let marquee = if h >= tall + 7 { 3 } else { 1 };
        let machine_h = marquee + tall + 2;
        let left = w.saturating_sub(inner + 4) / 2;
        let top = h.saturating_sub(machine_h + 4) / 2;

        // Marquee: the title between bulbs that chase while the reels turn.
        let title = if inner >= 27 { "A T O M I C   L O T T E R Y" } else { "LOTTERY" };
        let bulbs = |c: &mut Canvas, y: usize| {
            for (i, x) in (left + 1..left + inner + 3).step_by(2).enumerate() {
                let beat = if landed { (since * 6.0) as usize + i % 2 } else { i + 300 - (t * 14.0) as usize % 300 };
                let on = if landed { since > PARTY || beat % 2 == 0 } else { beat % 4 == 0 };
                c.put(x, y, '●', if on { lerp_rgb(light, WHITE, 0.45) } else { lerp_rgb(light, NIGHT, 0.72) }, on);
            }
        };
        let mid = left + (inner + 4) / 2;
        if marquee == 3 {
            bulbs(&mut c, top);
        }
        let title_y = top + marquee / 2;
        for (i, ch) in title.chars().enumerate() {
            let wave = 0.5 + 0.5 * (t * 5.0 - i as f64 * 0.35).sin();
            c.put(mid.saturating_sub(title.len() / 2) + i, title_y, ch, lerp_rgb(light, WHITE, wave * 0.7), true);
        }
        if marquee == 3 {
            bulbs(&mut c, top + 2);
        }

        // The window with its reels.
        let frame = lerp_rgb(light, NIGHT, 0.35);
        let (y0, y1) = (top + marquee, top + marquee + tall + 1);
        for x in left + 1..left + inner + 3 {
            let seam = reels > 1 && (x - left - 1) % (cell + 1) == 0 && x > left + 1 && x < left + inner + 2;
            c.put(x, y0, if seam { '┬' } else { '─' }, frame, false);
            c.put(x, y1, if seam { '┴' } else { '─' }, frame, false);
        }
        for (x, y, ch) in [(left + 1, y0, '╭'), (left + inner + 2, y0, '╮'), (left + 1, y1, '╰'), (left + inner + 2, y1, '╯')] {
            c.put(x, y, ch, frame, false);
        }
        let half = tall as isize / 2;
        let line_y = y0 + 1 + half as usize;
        for r in 0..reels {
            let reel = if reels == 1 { 2 } else { r };
            let x0 = left + 2 + r * (cell + 1);
            let (stop, turns) = REELS[reel];
            // Fast at first, then braking onto the winner with a small bounce.
            let p = (t / stop).clamp(0.0, 1.0);
            let turned = turns as f64 * (1.0 - (1.0 - p).powi(3));
            let after = t - stop;
            let bounce = if after > 0.0 { 0.9 * (-after * 9.0).exp() * (after * 26.0).sin() } else { 0.0 };
            let pos = turned + bounce;
            let speed = turns as f64 * 3.0 * (1.0 - p).powi(2) / stop;
            let base = pos.round();
            for off in -half..=half {
                let name = short(self.on_reel(reel, base as isize - off));
                let y = (line_y as isize + off) as usize;
                // Rows fade as they roll away from the pay line.
                let depth = ((off as f64 + pos - base).abs() / (half as f64 + 0.8)).min(1.0);
                let blur = (speed / 60.0).min(0.45);
                let stopped = after >= 0.0 && off == 0;
                let flash = if stopped { (1.0 - after / 0.35).max(0.0) } else { 0.0 };
                let rgb = lerp_rgb(model_glow(self.on_reel(reel, base as isize - off)), NIGHT, (depth * 0.85 + blur).min(0.9));
                let shown = trunc(name, cell - 2);
                let pad = (cell - vis(&shown)) / 2;
                for (i, ch) in shown.chars().enumerate() {
                    // At speed the letters smear into streaks.
                    let smear = speed > 34.0 && (i * 5 + base as usize * 3) % 3 == 0;
                    c.put(x0 + pad + i, y, if smear { '▒' } else { ch }, lerp_rgb(rgb, WHITE, flash.max(if stopped { 0.25 } else { 0.0 })), stopped);
                }
            }
        }
        for y in y0 + 1..y1 {
            for r in 0..=reels {
                let on_line = y == line_y && (r == 0 || r == reels);
                let ch = if !on_line { '│' } else if r == 0 { '▶' } else { '◀' };
                let rgb = if on_line { lerp_rgb(light, WHITE, 0.4) } else { frame };
                c.put(left + 1 + r * (cell + 1), y, ch, rgb, on_line);
            }
        }

        // The lever.
        if lever {
            let pulled = if t < PULL { (t / PULL * std::f64::consts::PI).sin() } else { 0.0 };
            let (x, travel) = (left + inner + 5, (tall - 1) as f64);
            let knob = y0 + 1 + (pulled * travel).round() as usize;
            for y in knob.min(line_y + 1)..=knob.max(line_y + 1) {
                c.put(x, y, '┃', lerp_rgb(light, NIGHT, 0.4), false);
            }
            c.put(x - 1, line_y + 1, '━', lerp_rgb(light, NIGHT, 0.4), false);
            c.put(x, knob, '●', (255, 96, 96), true);
        }

        // Sparks fly from the pay line when the last reel stops.
        if landed && since < PARTY {
            for i in 0..70u64 {
                let r = |salt: u64| {
                    let mut v = self.seed ^ (i * 7919 + salt).wrapping_mul(0x9E37_79B9_7F4A_7C15);
                    v = (v ^ (v >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
                    v = (v ^ (v >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
                    ((v ^ (v >> 31)) % 1000) as f64 / 1000.0
                };
                let life = 0.9 + r(1) * (PARTY - 0.9);
                if since > life {
                    continue;
                }
                let (angle, force) = (r(2) * std::f64::consts::TAU, 8.0 + r(3) * 34.0);
                let drag = (1.0 - (-since * 1.8).exp()) / 1.8;
                let x = mid as f64 + angle.cos() * force * 1.9 * drag;
                let y = line_y as f64 + angle.sin() * force * 0.62 * drag + 3.2 * since * since;
                if x < 0.0 || y < 0.0 {
                    continue;
                }
                let fade = since / life;
                let ch = ['✦', '●', '◦', '·', '✧'][if fade > 0.7 { 3 } else { i as usize % 5 }];
                c.behind(x as usize, y as usize, ch, lerp_rgb(lerp_rgb(win, WHITE, r(4) * 0.7), NIGHT, fade * 0.8));
            }
        }

        // What it means.
        let y = y1 + 2;
        if landed {
            let size = ctx.map(|n| format!(" · {} context", k(n))).unwrap_or_default();
            let id = trunc(id, w.saturating_sub(4 + size.len()));
            let x = w.saturating_sub(vis(&id) + size.len() + 2) / 2;
            c.text(x, y, "◉ ", win, true);
            c.text(x + 2, y, &id, lerp_rgb(win, WHITE, 0.35), true);
            c.text(x + 2 + vis(&id), y, &size, (154, 158, 172), false);
        } else {
            let msg = format!("{} models in the drum", self.pool.len());
            c.text(w.saturating_sub(msg.len()) / 2, y, &msg, (154, 158, 172), false);
        }
        c.rows()
    }
}

/// A grid of single-width characters.
struct Canvas {
    w: usize,
    cells: Vec<(char, Rgb, bool)>,
}

impl Canvas {
    fn new(w: usize, h: usize) -> Self {
        Canvas { w: w.max(1), cells: vec![(' ', NIGHT, false); w.max(1) * h] }
    }

    fn put(&mut self, x: usize, y: usize, ch: char, rgb: Rgb, bold: bool) {
        if x < self.w && let Some(cell) = self.cells.get_mut(y * self.w + x) {
            *cell = (if cw(ch) == 1 { ch } else { '?' }, rgb, bold);
        }
    }

    /// Draws only where nothing is yet.
    fn behind(&mut self, x: usize, y: usize, ch: char, rgb: Rgb) {
        if x < self.w && self.cells.get(y * self.w + x).is_some_and(|c| c.0 == ' ') {
            self.put(x, y, ch, rgb, false);
        }
    }

    fn text(&mut self, x: usize, y: usize, text: &str, rgb: Rgb, bold: bool) {
        for (i, ch) in text.chars().enumerate() {
            self.put(x + i, y, ch, rgb, bold);
        }
    }

    fn rows(self) -> Vec<String> {
        let row = |cells: &[(char, Rgb, bool)]| {
            let end = cells.iter().rposition(|c| c.0 != ' ').map_or(0, |i| i + 1);
            let mut ink = Ink::default();
            cells[..end].iter().for_each(|(ch, rgb, bold)| ink.put(*ch, *rgb, *bold));
            ink.done()
        };
        self.cells.chunks(self.w).map(row).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn models(ids: &[&str]) -> Vec<(String, Option<u64>)> {
        ids.iter().map(|m| (m.to_string(), Some(200_000))).collect()
    }

    #[test]
    fn any_chat_model_but_the_current_one_can_win() {
        let list = models(&["claude-opus-5-5", "gpt-5.5", "or:google/gemini-3.5-pro", "text-embedding-3-large", "whisper-1"]);
        let mut l = Lottery::new(&list, "gpt-5.5", true).unwrap();
        let mut seen = std::collections::HashSet::new();
        for _ in 0..200 {
            l.spin(true);
            seen.insert(l.won().unwrap().to_string());
        }
        assert_eq!(seen, ["claude-opus-5-5", "or:google/gemini-3.5-pro"].map(String::from).into());
        assert!(Lottery::new(&models(&["gpt-5.5", "whisper-1"]), "gpt-5.5", true).is_none());
        l.spin(false);
        assert!(l.won().is_none() && l.moving());
    }

    #[test]
    fn every_reel_stops_on_the_winner_at_any_size() {
        let list = models(&["claude-opus-5-5", "gpt-5.5", "or:google/gemini-3.5-pro", "a-model-with-a-really-very-long-name-indeed"]);
        let mut l = Lottery::new(&list, "", true).unwrap();
        for winner in 0..list.len() {
            l.winner = winner;
            for r in 0..3 {
                assert_eq!(l.on_reel(r, REELS[r].1 as isize), list[winner].0);
            }
            let end = strip_ansi(&l.scene(120, 30, 20.0).join("\n"));
            let shown = trunc(short(&list[winner].0), NAME_W);
            let pay_line = end.lines().find(|r| r.contains('▶')).unwrap();
            assert_eq!(pay_line.matches(&shown).count(), 3, "{end}");
            assert!(end.contains(&format!("◉ {}", list[winner].0)), "{end}");
        }
        for (w, h) in [(20, 4), (30, 10), (60, 14), (80, 21), (160, 50)] {
            for t in [0.0, 0.3, 1.4, 2.9, 3.05, 4.0, 20.0] {
                let rows = l.scene(w, h, t);
                assert_eq!(rows.len(), h);
                assert!(rows.iter().all(|r| vis(r) <= w), "{w}x{h} at {t}");
            }
        }
    }
}
