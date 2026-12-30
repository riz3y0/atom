//! Full-screen TUI: header, scrollable transcript, input box, footer.
//! Each frame is diffed against the previous one; only changed cells are written.

mod panel;
mod workspace;
mod preview;
mod enhance;
mod glow;
mod mods;
mod voice;
mod discord;
mod lottery;
mod pointer;
mod screen;
use glow::{Ink, dim, glow, hot, mini_atom};
use panel::Panel;
use pointer::{END, Hit, MODELS, Pointer, SESSION, Spin, aside, hints, picked, touch};
pub(crate) use screen::{enter, leave};
use crate::agent::VerifiedLedger;
use crate::Res;
use crate::agent::{Agent, AskReq, CallState, Cmd, Ev, Past, Stats};
use crate::config::{self, Auth, Config, data_dir};
use crate::providers::{self, Provider};
use crate::settings;
use crate::tools::{self, CheckpointSummary};
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEventKind};
use crossterm::terminal::{self, BeginSynchronizedUpdate, Clear, ClearType, EndSynchronizedUpdate};
use crossterm::{cursor, queue};
use serde_json::Value;
use std::borrow::Cow;
use std::collections::{HashMap, VecDeque};
use std::io::Write;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};
use unicode_width::UnicodeWidthChar;

const RST: &str = "\x1b[0m";
const BOLD: &str = "\x1b[1m";
const DIM: &str = "\x1b[2m";
const ITALIC: &str = "\x1b[3m";
const UNDER: &str = "\x1b[4m";
const STRIKE: &str = "\x1b[9m";

// Quiet greys and semantic status colors. ACCENT, VIOLET and their backgrounds stand for
// the model's glow and are filled in when a frame is drawn (see `glow::tints`).
const RED: &str = "\x1b[38;2;231;165;165m";
const GREEN: &str = "\x1b[38;2;182;203;169m";
const YELLOW: &str = "\x1b[38;2;223;204;159m";
const MAGENTA: &str = "\x1b[38;2;202;186;221m";
const CYAN: &str = "\x1b[38;2;172;208;203m";
const ACCENT: &str = "\x1b[38;2;202;186;221m";
const VIOLET_DEEP: &str = "\x1b[38;2;144;134;170m";
const VIOLET: &str = "\x1b[38;2;179;199;223m";
const ORCHID: &str = "\x1b[38;2;202;186;221m";
const LAVENDER: &str = "\x1b[38;2;242;242;242m";
const PINK_GLOW: &str = "\x1b[38;2;223;154;175m";
const PLUM_MUTED: &str = "\x1b[38;2;154;158;172m";
const PLUM_FAINT: &str = "\x1b[38;2;112;116;130m";
const BG_VELVET: &str = "\x1b[48;2;24;24;24m";
const BG_SELECT: &str = "\x1b[48;2;61;61;61m";
const BG_DIFF_ADD: &str = "\x1b[48;2;28;48;40m";
const BG_DIFF_DEL: &str = "\x1b[48;2;56;36;39m";
const BG_DIFF_HUNK: &str = "\x1b[48;2;36;40;51m";
const BG_CARD_HDR: &str = "\x1b[48;2;37;37;37m";

const SPIN: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

/// Reduced motion: running rows show a still mark instead of a spinner.
static STILL: AtomicBool = AtomicBool::new(false);

fn still() -> bool {
    STILL.load(Relaxed)
}

/// `ATOM_REDUCED_MOTION` (anything but 0 = on) wins over the saved setting.
fn reduced_motion(raw: &Value) -> bool {
    std::env::var_os("ATOM_REDUCED_MOTION").filter(|s| !s.is_empty()).map_or_else(|| settings::on(raw, "reduced_motion"), |s| s != "0")
}

/// The spinner frame for something that started `ms` ago.
fn spin(ms: u128) -> String {
    if still() {
        return "⋯".into();
    }
    let (own, at) = (crate::mods::session(), (ms / 80) as usize);
    let frames = &own.look.spinner;
    if frames.is_empty() { SPIN[at % SPIN.len()].into() } else { frames[at % frames.len()].clone() }
}
/// Re-send the cache shortly before its 5-minute TTL runs out.
const PING_EVERY: Duration = Duration::from_secs(240);
const MAX_INPUT_ROWS: usize = 8;
const CTRL_C_WINDOW: Duration = Duration::from_millis(2500);
const ASK_ENTER_GUARD: Duration = Duration::from_millis(300);
const TOAST_DURATION: Duration = Duration::from_millis(2200);
const ESC_REWIND_WINDOW: Duration = Duration::from_millis(900);
/// How long a finished call cools from its glow to its resting colours.
const TOOL_COOL: Duration = Duration::from_millis(600);
/// The welcome screen forms at the full frame rate for this long.
const WELCOME_SECS: u64 = 4;
/// The welcome atom comes to rest once nobody has touched anything for this long.
const WELCOME_IDLE: Duration = Duration::from_secs(30);
/// The new size shows this long after the window changed.
const RESIZE_NOTE: Duration = Duration::from_millis(900);
/// The least time between two frames. The Windows console parses output far slower than Unix
/// terminals: 60 full frames a second while text streams starved key handling.
const FRAME: Duration = Duration::from_millis(if cfg!(windows) { 33 } else { 16 });
/// The pace of spinners.
const CALM: Duration = Duration::from_millis(if cfg!(windows) { 60 } else { 33 });
const MENU_SLIDE_DURATION: Duration = Duration::from_millis(110);
/// How long the row a menu selection left takes to fade.
const MENU_TRAIL: Duration = Duration::from_millis(160);

fn ease_out_cubic(t: f64) -> f64 {
    1.0 - (1.0 - t.clamp(0.0, 1.0)).powi(3)
}

fn lerp_rgb(a: (u8, u8, u8), b: (u8, u8, u8), t: f64) -> (u8, u8, u8) {
    let t = t.clamp(0.0, 1.0);
    let mix = |x: u8, y: u8| -> u8 { ((x as f64) + ((y as f64) - (x as f64)) * t).round().clamp(0.0, 255.0) as u8 };
    (mix(a.0, b.0), mix(a.1, b.1), mix(a.2, b.2))
}

/// A seamless loop of colours around the model's glow.
fn spectrum(t: f64) -> (u8, u8, u8) {
    let g = glow();
    let stops = [dim(0.2), g, hot(0.4), hot(0.8), lerp_rgb(g, (g.2, g.0, g.1), 0.35)];
    let p = t.rem_euclid(1.0) * stops.len() as f64;
    let i = (p.floor() as usize) % stops.len();
    let j = (i + 1) % stops.len();
    lerp_rgb(stops[i], stops[j], p - p.floor())
}

fn fg_rgb(rgb: (u8, u8, u8)) -> String {
    format!("\x1b[38;2;{};{};{}m", rgb.0, rgb.1, rgb.2)
}

/// Smoothly color each non-space character across the glow's `spectrum`.
fn gradient_text(text: &str, phase: f64, span: f64) -> String {
    let chars: Vec<char> = text.chars().collect();
    if chars.is_empty() {
        return String::new();
    }
    let denom = chars.len().saturating_sub(1).max(1) as f64;
    let mut out = String::with_capacity(text.len() * 20 + 8);
    let mut last_rgb: Option<(u8, u8, u8)> = None;
    for (i, ch) in chars.into_iter().enumerate() {
        if ch == ' ' {
            out.push(' ');
            continue;
        }
        let rgb = spectrum(phase + (i as f64 / denom) * span);
        if last_rgb != Some(rgb) {
            out.push_str(&format!("\x1b[38;2;{};{};{}m", rgb.0, rgb.1, rgb.2));
            last_rgb = Some(rgb);
        }
        out.push(ch);
    }
    out.push_str(RST);
    out
}

/// Claude Code-style luminous sweeping Gaussian highlight band (~1.8s smooth sweep).
fn shimmer_text(text: &str, elapsed_ms: u128, base: (u8, u8, u8), peak: (u8, u8, u8)) -> String {
    let chars: Vec<char> = text.chars().collect();
    let n = chars.len();
    if n == 0 {
        return String::new();
    }
    const PERIOD_MS: u128 = 1800;
    let cyc = ((elapsed_ms % PERIOD_MS) as f64) / (PERIOD_MS as f64);
    let center = -0.35 + cyc * 1.70;
    let sigma = 0.19;
    let denom = n.saturating_sub(1).max(1) as f64;
    let mut out = String::with_capacity(text.len() * 20 + 4);
    let mut last_rgb: Option<(u8, u8, u8)> = None;
    for (i, ch) in chars.into_iter().enumerate() {
        if ch == ' ' {
            out.push(' ');
            continue;
        }
        let pos = i as f64 / denom;
        let d = (pos - center) / sigma;
        let glow = (-0.5 * d * d).exp();
        let rgb = lerp_rgb(base, peak, glow);
        if last_rgb != Some(rgb) {
            out.push_str(&format!("\x1b[38;2;{};{};{}m", rgb.0, rgb.1, rgb.2));
            last_rgb = Some(rgb);
        }
        out.push(ch);
    }
    out.push_str(RST);
    out
}

/// Full-width hairline that fades out towards both ends.
fn gradient_rule(w: usize) -> String {
    let mut ink = Ink::default();
    for i in 0..w {
        let arch = (i as f64 / w.saturating_sub(1).max(1) as f64 * std::f64::consts::PI).sin();
        ink.put('─', lerp_rgb((52, 55, 68), dim(0.35), (arch * 12.0).round() / 12.0), false);
    }
    ink.done()
}

/// Real-time 3D-projected Rutherford/Bohr Atom rendered onto a high-resolution Unicode Braille grid
/// lit by the model's glow: 3 tilted precessing orbits, 3 electrons with fading comet trails,
/// a pulsing nucleus that sends out photons, and smooth `boot_p` (0.0 -> 1.0) orbital ignition.
/// `lean` turns it sideways and down, from -1 to 1.
fn render_ascii_atom(cols: usize, rows: usize, t_secs: f64, boot_p: f64, lean: (f64, f64)) -> Vec<String> {
    if cols == 0 || rows == 0 {
        return vec![];
    }
    let boot_p = boot_p.clamp(0.0, 1.0);

    #[derive(Clone, Copy)]
    struct Cell {
        bits: u8,
        z: f64,
        rgb: (u8, u8, u8),
        prio: u8,
        overlay: Option<char>,
        bold: bool,
    }
    let mut grid = vec![
        Cell { bits: 0, z: -1e9, rgb: (0, 0, 0), prio: 0, overlay: None, bold: false };
        cols * rows
    ];

    const BRAILLE_BIT: [[u8; 4]; 2] = [
        [0x01, 0x02, 0x04, 0x40],
        [0x08, 0x10, 0x20, 0x80],
    ];

    let pw = (cols * 2) as f64;
    let ph = (rows * 4) as f64;
    let cx_p = (pw - 1.0) * 0.5;
    let cy_p = (ph - 1.0) * 0.5;
    // Slight horizontal expansion makes the 3-orbit atom fill the wide terminal canvas gracefully
    // while keeping all 3 tilted orbits strictly inside [0, pw) x [0, ph).
    let ry = (ph * 0.49).min(pw * 0.46);
    let rx = (ry * 1.42).min(pw * 0.46);

    let plot_dot = |grid: &mut [Cell], sx: isize, sy: isize, z: f64, rgb: (u8, u8, u8), prio: u8| {
        if sx < 0 || sy < 0 || (sx as usize) >= cols * 2 || (sy as usize) >= rows * 4 {
            return;
        }
        let cx = (sx as usize) / 2;
        let cy = (sy as usize) / 4;
        let dx = (sx as usize) % 2;
        let dy = (sy as usize) % 4;
        let cell = &mut grid[cy * cols + cx];
        cell.bits |= BRAILLE_BIT[dx][dy];
        if prio > cell.prio || (prio == cell.prio && z >= cell.z) {
            cell.prio = prio;
            cell.z = z;
            cell.rgb = rgb;
        }
    };

    let set_overlay = |grid: &mut [Cell], cx: usize, cy: usize, ch: char, z: f64, rgb: (u8, u8, u8), prio: u8, bold: bool| {
        if cx >= cols || cy >= rows {
            return;
        }
        let cell = &mut grid[cy * cols + cx];
        if prio > cell.prio || (prio == cell.prio && z >= cell.z) {
            cell.prio = prio;
            cell.z = z;
            cell.rgb = rgb;
            cell.overlay = Some(ch);
            cell.bold = bold;
        }
    };

    let pi = std::f64::consts::PI;
    let rolls = [0.0, pi / 3.0, -pi / 3.0];
    let speeds = [1.55_f64, 1.95_f64, 1.30_f64];
    let offsets = [0.35_f64, 2.45_f64, 4.65_f64];
    let precess = 0.08 * (t_secs * 0.42).sin();
    let ((yaw_s, yaw_c), (pitch_s, pitch_c)) = ((lean.0 * 0.35).sin_cos(), (lean.1 * 0.30).sin_cos());

    // Helper: project orbital parameter `theta` on orbit `k` to sub-pixel coords + 3D depth `z`.
    let project = |k: usize, theta: f64, scale: f64| -> (f64, f64, f64) {
        let inc = 0.36 + 0.055 * (t_secs * 0.65 + (k as f64) * 2.1).sin();
        let x0 = theta.cos() * scale;
        let z0 = theta.sin() * scale;
        let y1 = -z0 * inc.sin();
        let z1 = z0 * inc.cos();
        let roll = rolls[k] + precess * if k == 0 { 1.0 } else { -0.6 };
        let (sr, cr) = roll.sin_cos();
        let px = x0 * cr - y1 * sr;
        let py = x0 * sr + y1 * cr;
        // A turned point stays on its sphere, so it can't leave the canvas.
        let (px, z) = (px * yaw_c + z1 * yaw_s, z1 * yaw_c - px * yaw_s);
        let (py, z) = (py * pitch_c + z * pitch_s, z * pitch_c - py * pitch_s);
        (cx_p + px * rx, cy_p + py * ry, z)
    };

    // 1. Draw the 3 tilted 3D elliptical orbital rings with smooth boot sweep & depth shading.
    let samples = ((cols + rows) * 5).clamp(110, 260);
    for k in 0..3 {
        let raw_p = (boot_p - 0.08 - (k as f64) * 0.09) / 0.56;
        if raw_p <= 0.0 {
            continue;
        }
        let op = ease_out_cubic(raw_p);
        let scale = 0.35 + 0.65 * op;
        let max_angle = pi * op;
        let steps = ((samples as f64 * op).ceil() as usize).max(12);
        for s in 0..=steps {
            let frac = (s as f64) / (steps as f64);
            // Sweep symmetrically in both directions from theta = 0.
            for dir in [-1.0_f64, 1.0_f64] {
                let theta = dir * frac * max_angle;
                let (sx, sy, z) = project(k, theta, scale);
                let shimmer = 0.5 + 0.5 * (theta * 2.0 - t_secs * 1.4 + (k as f64) * 1.3).sin();
                let rgb = if z >= 0.0 {
                    let front_t = (z / 0.95).clamp(0.0, 1.0);
                    let base = lerp_rgb(dim(0.35), glow(), front_t);
                    lerp_rgb(base, hot(0.6), shimmer * 0.35)
                } else {
                    let back_t = ((-z) / 0.95).clamp(0.0, 1.0);
                    lerp_rgb(dim(0.5), dim(0.76), back_t)
                };
                plot_dot(&mut grid, sx.round() as isize, sy.round() as isize, z, rgb, 1);
            }
        }
    }

    // 2. Pulsing Quantum Nucleus at exact center.
    let mx = cols / 2;
    let my = rows / 2;
    let pulse = 0.5 + 0.5 * (t_secs * 2.9).sin();
    let nuc_core_rgb = lerp_rgb(hot(0.6), glow::WHITE, pulse);
    let nuc_aura_rgb = lerp_rgb(glow(), hot(0.4), pulse);

    if boot_p < 0.08 {
        set_overlay(&mut grid, mx, my, '·', 0.05, hot(0.3), 4, false);
    } else if boot_p < 0.22 {
        set_overlay(&mut grid, mx, my, '✦', 0.05, nuc_core_rgb, 4, true);
    } else {
        // Soft Braille micro-halo directly around center cell.
        let halo_r = 1.6 + 0.7 * pulse;
        for a in 0..8 {
            let ang = (a as f64) * pi * 0.25 + t_secs * 0.9;
            let hx = (cx_p + ang.cos() * halo_r * 1.3).round() as isize;
            let hy = (cy_p + ang.sin() * halo_r).round() as isize;
            plot_dot(&mut grid, hx, hy, 0.02, lerp_rgb(dim(0.2), hot(0.35), pulse), 3);
        }
        let aura_ch = if pulse > 0.55 { '✦' } else { '◈' };
        if cols >= 20 && mx >= 1 && mx + 1 < cols {
            set_overlay(&mut grid, mx - 1, my, aura_ch, 0.04, nuc_aura_rgb, 3, false);
            set_overlay(&mut grid, mx + 1, my, aura_ch, 0.04, nuc_aura_rgb, 3, false);
        }
        set_overlay(&mut grid, mx, my, '◉', 0.08, nuc_core_rgb, 4, true);
    }

    // Photons leave the nucleus and fade on the way out.
    if boot_p >= 1.0 {
        for i in 0..14 {
            let age = (t_secs * 0.38 + i as f64 * 0.6180).fract();
            let angle = i as f64 * 2.399_963 + (t_secs * 0.38 + i as f64 * 0.6180).floor() * 1.7;
            let (x, y) = (cx_p + angle.cos() * rx * age * 1.25, cy_p + angle.sin() * ry * age * 1.05);
            plot_dot(&mut grid, x.round() as isize, y.round() as isize, -5.0, lerp_rgb(hot(0.3), glow::NIGHT, 0.25 + age * 0.7), 0);
        }
    }

    // 3. Draw 3 luminous orbiting electrons with fading comet trails.
    let elec_raw = (boot_p - 0.45) / 0.50;
    if elec_raw > 0.0 {
        let ep = ease_out_cubic(elec_raw);
        const TRAIL: f64 = 24.0;
        let trail_steps = ((TRAIL * ep).round() as usize).max(1);
        for k in 0..3 {
            let head_theta = t_secs * speeds[k] + offsets[k];
            for step in (1..=trail_steps).rev() {
                let frac = (step as f64) / TRAIL; // 0 = near head, 1 = tail end
                let theta = head_theta - (step as f64) * 0.055;
                let (sx, sy, z) = project(k, theta, 1.0);
                let mut rgb = if frac < 0.25 {
                    lerp_rgb(glow::WHITE, hot(0.5), frac / 0.25)
                } else if frac < 0.60 {
                    lerp_rgb(hot(0.5), glow(), (frac - 0.25) / 0.35)
                } else {
                    lerp_rgb(glow(), dim(0.5), (frac - 0.60) / 0.40)
                };
                if z < -0.15 {
                    rgb = lerp_rgb(rgb, dim(0.76), 0.35);
                }
                let fade = ep * (1.0 - frac * 0.45);
                rgb = lerp_rgb(dim(0.76), rgb, fade);
                let rx_p = sx.round() as isize;
                let ry_p = sy.round() as isize;
                plot_dot(&mut grid, rx_p, ry_p, z + 0.02, rgb, 2);
                if step <= 4 {
                    plot_dot(&mut grid, rx_p + 1, ry_p, z + 0.01, lerp_rgb(rgb, glow(), 0.35), 2);
                }
            }
            // Crisp electron head glyph.
            let (sx, sy, z) = project(k, head_theta, 1.0);
            let ex = (sx.round() as isize).clamp(0, (cols * 2 - 1) as isize) as usize / 2;
            let ey = (sy.round() as isize).clamp(0, (rows * 4 - 1) as isize) as usize / 4;
            let (ch, rgb, bold) = if z >= 0.15 {
                ('◉', lerp_rgb(hot(0.5), glow::WHITE, 0.5 + 0.5 * ep), true)
            } else if z >= -0.25 {
                ('●', hot(0.35), true)
            } else {
                ('◦', dim(0.3), false)
            };
            // Keep nucleus dominant unless the electron passes strictly in front of it.
            let prio = if ex == mx && ey == my && z <= 0.20 { 3 } else { 5 };
            set_overlay(&mut grid, ex, ey, ch, z + 0.15, rgb, prio, bold);
        }
    }

    // 4. Emit compact ANSI rows with run-length color coalescing.
    let mut out = Vec::with_capacity(rows);
    for cy in 0..rows {
        let mut line = String::with_capacity(cols * 8);
        let mut last_style: Option<((u8, u8, u8), bool)> = None;
        let mut any_styled = false;
        for cx in 0..cols {
            let cell = grid[cy * cols + cx];
            let glyph = if let Some(ch) = cell.overlay {
                ch
            } else if cell.bits != 0 {
                char::from_u32(0x2800 + cell.bits as u32).unwrap_or(' ')
            } else {
                ' '
            };
            if glyph == ' ' {
                if last_style.is_some() {
                    line.push_str(RST);
                    last_style = None;
                }
                line.push(' ');
            } else {
                let style = (cell.rgb, cell.bold);
                if last_style != Some(style) {
                    if last_style.is_some_and(|(_, b)| b && !cell.bold) {
                        line.push_str(RST);
                    }
                    if cell.bold && !last_style.is_some_and(|(_, b)| b) {
                        line.push_str(BOLD);
                    }
                    line.push_str(&format!("\x1b[38;2;{};{};{}m", cell.rgb.0, cell.rgb.1, cell.rgb.2));
                    last_style = Some(style);
                    any_styled = true;
                }
                line.push(glyph);
            }
        }
        if any_styled && last_style.is_some() {
            line.push_str(RST);
        }
        out.push(line);
    }
    out
}

fn color_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::var_os("NO_COLOR").is_none() && std::env::var("TERM").ok().as_deref() != Some("dumb")
    })
}

const EFFORTS: [(&str, &str); 6] = [
    ("low", "fastest, fewest tokens"),
    ("medium", "balanced"),
    ("high", "more thorough"),
    ("xhigh", "for hard agentic work"),
    ("max", "slowest, most thorough"),
    ("default", "the model's default"),
];

const SLIM_MODES: [(&str, &str); 3] = [
    ("auto", "cache-aware: prune the turn the cache goes cold or degrades (default)"),
    ("on", "always prune stale tool output"),
    ("off", "append-only (preserve prompt cache prefix)"),
];

#[derive(Clone)]
struct Entry {
    /// Text shown in the left column of the popup.
    label: String,
    desc: String,
    /// When true, Enter submits immediately; otherwise it completes into the input.
    run: bool,
    /// When set, completion replaces `input[start..end]` with `replacement` instead of replacing the whole input.
    replace: Option<(usize, usize, String)>,
    /// Informational placeholder row (not selectable/actionable).
    placeholder: bool,
}

/// (name, description, takes an argument), in the order the menu shows them.
const COMMANDS: [(&str, &str, bool); 51] = [
    ("model", "show or set the model", true),
    ("resume", "switch to a saved session of this directory", true),
    ("undo", "revert files and conversation to a checkpoint", true),
    ("lottery", "slot machine that picks a random model", false),
    ("effort", "low, medium, high, xhigh, max, or default", true),
    ("review", "adversarial diff review (bugs, edge cases, callers)", false),
    ("diff", "show workspace git diff summary", false),
    ("copy", "copy last reply · code · output · all (or drag over text)", false),
    ("goal", "keep working on TEXT across turns until it's really done · clear", true),
    ("enhance", "rewrite a prompt so atom can do it in one go · ctrl+g", true),
    ("voice", "dictate: speak, and the words are typed for you · ctrl+t", false),
    ("help", "keys and commands", false),
    ("clear", "start a new session", false),
    ("context", "inspect request · system, tools or message number", false),
    ("compact", "summarize the conversation to free context", false),
    ("prune", "instantly drop stale old tool outputs (0 API cost)", false),
    ("slim", "context diet mode: auto (cache-aware, default), on (always prune), off (append-only)", true),
    ("pin", "keep a session instruction across compaction", true),
    ("unpin", "remove a pin by number", true),
    ("drop", "remove tool output by message number", true),
    ("cost", "show token usage, cache savings, and estimated cost", false),
    ("status", "inspect session checks, touched files, plan and usage (F2)", false),
    ("timeline", "Time Machine · F3", false),
    ("checkpoints", "list saved file checkpoints", false),
    ("rewind", "alias for /undo: rewind to a checkpoint", true),
    ("fork", "branch this session into a new one", false),
    ("search", "search saved sessions for text", true),
    ("export", "export this session transcript to markdown [path]", false),
    ("tools", "tool calls · status, arguments, output, diffs", false),
    ("workspace", "split view · F4 or PATH", false),
    ("preview", "file, web URL or last shell output", true),
    ("map", "show ranked PageRank repo-map & symbols", false),
    ("lsp", "show active LSP servers and diagnostics", false),
    ("selftest", "simulate a fake model calling tools at 1–100,000 TPS", false),
    ("memory", "show learned project memories for this repo", false),
    ("remember", "save a project decision · KEY NOTE", true),
    ("forget", "delete a project decision · KEY", true),
    ("jobs", "list background shell jobs", false),
    ("agents", "the agent team: who is doing what", false),
    ("swarm", "do TEXT with a team of agents; you choose how many · stop", true),
    ("palette", "search actions and sessions · Ctrl+P", false),
    ("settings", "view and change saved settings · KEY VALUE", false),
    ("fast", "toggle fast output mode (supported models, premium price)", false),
    ("route", "opt in · MODEL MODEL … from fast to strong, or off", true),
    ("theme", "colours from a mod, or default", true),
    ("mcp", "MCP servers and their tools", false),
    ("mods", "customize atom: install and manage mods · /mods help", false),
    ("skills", "installed and suggested skills", false),
    ("login", "switch provider or account", false),
    ("providers", "providers found on this machine, with model counts", false),
    ("exit", "quit (resume later with atom -c)", false),
];

/// Where each group of `COMMANDS` starts.
const GROUPS: [(&str, &str); 5] = [("model", "everyday"), ("context", "context"), ("status", "session"), ("tools", "project"), ("palette", "setup")];

fn command_group(name: &str) -> &'static str {
    let mut group = "";
    for (n, _, _) in COMMANDS {
        group = GROUPS.iter().find(|g| g.0 == n).map_or(group, |g| g.1);
        if n == name {
            return group;
        }
    }
    ""
}

const KEYS: &str = "Ctrl+P commands · F3 timeline · F4 workspace · F2 session details · ctrl+r search prompt history · !cmd runs a shell command · @file fuzzy-completes workspace paths · ctrl+e expands/collapses tool outputs (when input is empty; or alt+e anytime) · ctrl+o expands reasoning · ctrl+b backgrounds a running command · enter while busy queues · ctrl+enter or alt+s steers/sends queued messages now · ctrl+x pops last queued message to edit · ctrl+v pastes a clipboard image · ctrl+g enhances your prompt · ctrl+t or the microphone types what you say · click whatever lights up under the mouse · drag over text or double-click a word to copy it · /copy code|output|all · shift+enter, alt+enter or ctrl+j newline · alt+b/f or ctrl+←/→ word move · ctrl+u/k/w, alt+d kill · ctrl+y yank · esc interrupt · shift+tab auto-accept · pgup/pgdn or wheel scroll · ctrl+l redraw · double ctrl+c quit";

enum Msg {
    Preview(Instant, Res<Vec<String>>, Option<mpsc::Sender<Res<()>>>),
    Term(Event),
    Ev(Ev),
    ImagePasted(Result<String, String>),
    /// A prompt rewrite for the draft it was asked for.
    Enhanced(String, Res<String>),
    /// What was said in the recording with this number.
    Heard(u64, Res<String>),
    FilesLoaded(Vec<String>),
    SessionsLoaded(Vec<crate::agent::SessionInfo>),
    DiscoveryDone,
    SelftestLine(String, bool),
    /// A line from a mod's hook (true = it failed), and the status text of the mod named first.
    ModSays(String, bool),
    ModStatus(String, String),
    /// The terminal stopped delivering input for good.
    InputLost,
}

pub fn run(cfg: Config, resume: bool, yolo: bool, pick: bool) -> Res<()> {
    #[cfg(windows)]
    if crate::tools::stdin_is_pipe_not_console() {
        return Err("stdin isn't a console, so the interactive mode can't read keys (Git Bash/mintty without ConPTY?). \
Run atom from Windows Terminal, or via `winpty atom` in mintty; `atom -p \"task\"` works anywhere."
            .into());
    }
    let auto = Arc::new(AtomicBool::new(yolo));
    let cancel = Arc::new(AtomicBool::new(false));
    let mut agent = Agent::new(cfg, resume, auto.clone(), cancel.clone())?;
    agent.set_interactive();
    let opts = Opts {
        model: agent.shown_model(),
        effort: agent.api.cfg.effort.clone(),
        fast: agent.api.cfg.fast,
        keepalive_min: agent.api.cfg.keepalive_min,
        anthropic: agent.anthropic(),
        slim: agent.slim_active(),
    };
    let net_cfg = agent.home_config();
    let live_cfg = agent.api.cfg.clone();
    let pending_model = agent.has_pending_model();
    let (history, stats, detach, sid, steer, branch, todos, checkpoints, verified) = (
        agent.history(),
        agent.stats(),
        agent.detach(),
        agent.session_id(),
        agent.steer.clone(),
        agent.git_branch(),
        agent.todos(),
        agent.checkpoints(),
        agent.evidence(),
    );
    let (tx, rx) = mpsc::channel::<Msg>();
    let (ctx, crx) = mpsc::channel::<Cmd>();
    spawn_agent(agent, crx, tx.clone());

    enter()?;
    let paused = Arc::new(AtomicBool::new(false));
    let pause_ack = Arc::new(AtomicBool::new(false));
    spawn_input(tx.clone(), paused.clone(), pause_ack.clone());

    let mut ui = Ui::new(ctx, auto, cancel, paused, pause_ack, opts, stats);
    (ui.cfg, ui.tx, ui.detach, ui.steer) = (Some(net_cfg), Some(tx), detach, steer);
    let raw = &live_cfg.raw;
    ui.reduced_motion = reduced_motion(raw);
    STILL.store(ui.reduced_motion, Relaxed);
    ui.expand = settings::on(raw, "expand_thinking");
    ui.expand_tools = settings::on(raw, "expand_tools");
    ui.theme = raw["theme"].as_str().unwrap_or_default().into();
    let share = settings::on(raw, "discord");
    ui.live = Some(live_cfg);
    ui.pending_model = pending_model;
    ui.git_branch = branch;
    ui.notify_terminal = true;
    ui.todos = todos;
    ui.checkpoints = checkpoints;
    ui.evidence = verified;
    ui.has_convo = !history.is_empty();
    ui.restore(history);
    ui.session = sid;
    if pick {
        ui.set_input("/resume ");
    }
    // Off the agent thread: a prompt sent right away never waits on it.
    // The request also opens the shared connection pool.
    ui.discover(false);
    if ui.live.as_ref().is_some_and(|c| c.auth == Auth::Google) {
        ui.warm_conn(); // its model list comes from a CLI, not over the connection
    }
    ui.ensure_sessions();
    ui.watch_mods();
    ui.share_on_discord(share);
    if let Some(l) = crate::skills::untrusted_note(&std::env::current_dir().unwrap_or_default()) {
        ui.note(l);
    }
    ui.fire("session_start", "", "");
    // When a change last reached the screen; the frames an animation asks for don't count.
    let (mut shown, mut fresh) = (Instant::now(), false);
    let mut due = Some(shown);
    loop {
        if due.is_some_and(|t| t <= Instant::now()) {
            let drawn = Instant::now();
            if std::mem::take(&mut fresh) {
                shown = drawn;
            }
            ui.draw();
            // A frame that took long to build still leaves time for input before the next one.
            due = ui.wake().map(|d| (drawn + d).max(Instant::now() + Duration::from_millis(4)));
        }
        let first = match due {
            Some(t) => match rx.recv_timeout(t.saturating_duration_since(Instant::now())) {
                Ok(m) => Some(m),
                Err(mpsc::RecvTimeoutError::Timeout) => None,
                Err(_) => break,
            },
            None => match rx.recv() {
                Ok(m) => Some(m),
                Err(_) => break,
            },
        };
        // What arrives together shares a frame; a flood can't hold it back for long.
        let mut pace = Pace::Still;
        let until = Instant::now() + Duration::from_millis(8);
        let mut next = first;
        while let Some(m) = next {
            pace = pace.max(ui.handle(m));
            next = if Instant::now() < until { rx.try_recv().ok() } else { None };
        }
        if ui.quit {
            break;
        }
        if ui.tick() {
            pace = pace.max(Pace::Soon);
        }
        ui.tell_discord();
        let wanted = match pace {
            Pace::Still => None,
            // The first word after a pause goes straight out: only changes wait for each other.
            Pace::Soon => Some(shown + FRAME),
            Pace::Now => Some(Instant::now()),
        };
        fresh |= wanted.is_some();
        due = due.into_iter().chain(wanted).min();
    }
    leave();
    // Whoever could start more comes first.
    let commands = tools::last_commands();
    ui.cancel.store(true, Relaxed);
    crate::team::shutdown();
    crate::agent::cancel_bg_subagents();
    let jobs = (ui.jobs)().len();
    if jobs > 0 && !ui.keep_jobs {
        println!("atom: stopping {jobs} background job{}…", if jobs == 1 { "" } else { "s" });
    }
    for line in tools::close(commands, ui.keep_jobs) {
        println!("atom: {line}");
    }
    crate::mcp::stop();
    crate::lsp::stop_all();
    println!("atom: session saved · resume with `atom -c`");
    Ok(())
}

/// When a change belongs on screen.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Pace {
    /// Nothing visible changed (key releases, repeated mouse positions: constant on Windows).
    Still,
    /// With the next frame.
    Soon,
    /// At once: the answer to a key or a click.
    Now,
}

fn spawn_agent(mut a: Agent, rx: mpsc::Receiver<Cmd>, tx: mpsc::Sender<Msg>) {
    thread::spawn(move || {
        let mut emit = |e: Ev| {
            let _ = tx.send(Msg::Ev(e));
        };
        for c in rx {
            match c {
                Cmd::Prompt(t) => a.turn(t, &mut emit),
                Cmd::Compact => a.compact_now(&mut emit),
                Cmd::Prune => a.prune_now(&mut emit),
                Cmd::ContextMode(m) => a.set_context_mode(m, &mut emit),
                Cmd::Resume(id) => a.resume(&id, &mut emit),
                Cmd::Fork => a.fork_session(&mut emit),
                Cmd::Clear => match a.clear() {
                    Ok(()) => {
                        emit(Ev::Session { id: a.session_id(), history: vec![], forked: false });
                        emit(Ev::State(a.session_state()));
                        emit(Ev::Stats(a.stats()));
                        emit(Ev::Todos(a.todos()));
                        emit(Ev::Checkpoints(a.checkpoints()));
                        emit(Ev::Verified(a.evidence()));
                        emit(Ev::Info("new session".into()));
                    }
                    Err(e) => emit(Ev::Error(e)),
                },
                Cmd::Model(m) => a.select_model(m, &mut emit),
                Cmd::Effort(e) => a.set_effort(e, &mut emit),
                Cmd::Fast(f) => a.set_fast(f, &mut emit),
                Cmd::Config(c) => a.set_config(c, &mut emit),
                Cmd::Setting(k, v) => a.set_setting(k, v, &mut emit),
                Cmd::SetModels(m) => a.set_models(m, &mut emit),
                Cmd::Providers(p) => a.set_providers(p),
                Cmd::Shell(c) => a.shell(c, &mut emit),
                Cmd::Wake => a.wake(&mut emit),
                Cmd::Ping => a.ping(&mut emit),
                Cmd::Warm(cache) => a.warm(cache, &mut emit),
                Cmd::Configure(op, arg) => a.configure(&op, &arg, &mut emit),
                Cmd::Restore(id, i) => a.restore_file(id, i, &mut emit),
                Cmd::Undo(id) => a.undo(id, &mut emit),
                Cmd::Checkpoints => a.list_checkpoints(&mut emit),
                Cmd::Export(path) => a.export_session(path.as_deref(), &mut emit),
                Cmd::SearchSessions(q) => a.search_sessions(&q, &mut emit),
                Cmd::Diff => a.diff_summary(&mut emit),
                Cmd::Jobs => a.jobs_summary(&mut emit),
                Cmd::Review => a.review_diff(&mut emit),
                Cmd::RepoMap(q) => a.repo_map_summary(q.as_deref(), &mut emit),
                Cmd::LspStatus => a.lsp_status(&mut emit),
                Cmd::Memory => a.memory_summary(&mut emit),
            }
        }
    });
}

/// Reads terminal events; `paused` hands stdin to a cooked-mode prompt, with `ack` handshake.
fn spawn_input(tx: mpsc::Sender<Msg>, paused: Arc<AtomicBool>, ack: Arc<AtomicBool>) {
    thread::spawn(move || {
        let mut errors = 0u32;
        loop {
            if paused.load(Relaxed) {
                ack.store(true, Relaxed);
                thread::sleep(Duration::from_millis(20));
                continue;
            }
            ack.store(false, Relaxed);
            match event::poll(Duration::from_millis(100)) {
                Ok(true) => {
                    if paused.load(Relaxed) {
                        ack.store(true, Relaxed);
                        continue;
                    }
                    match event::read() {
                        Ok(e) => {
                            errors = 0;
                            #[cfg(windows)]
                            let events = coalesce_paste(e);
                            #[cfg(not(windows))]
                            let events = [e];
                            if events.into_iter().any(|e| tx.send(Msg::Term(e)).is_err()) {
                                break;
                            }
                        }
                        Err(_) if input_failed(&mut errors) => break,
                        Err(_) => {}
                    }
                }
                Ok(false) => errors = 0,
                Err(_) if input_failed(&mut errors) => break,
                Err(_) => {}
            }
        }
        // Input is gone for good: quit rather than sit there unable to read a key.
        let _ = tx.send(Msg::InputLost);
    });
}

/// A console read can fail transiently (Windows reports odd errors while the
/// window is being resized or focus moves); retry for a while instead of
/// silently ending input, which left atom drawing but deaf to every key.
fn input_failed(errors: &mut u32) -> bool {
    *errors += 1;
    thread::sleep(Duration::from_millis(50));
    *errors > 100
}

/// The Windows console has no bracketed paste: a paste arrives as one key
/// press per character, so every newline submitted a prompt, `y` could answer
/// an approval, and big pastes redrew once per character. Keys queued back to
/// back within a few milliseconds are a paste, not typing: send them as one.
#[cfg(windows)]
fn coalesce_paste(first: Event) -> Vec<Event> {
    fn text_of(e: &Event) -> Option<char> {
        let Event::Key(k) = e else { return None };
        if k.kind == KeyEventKind::Release {
            return None;
        }
        let (ctrl, alt) = (k.modifiers.contains(KeyModifiers::CONTROL), k.modifiers.contains(KeyModifiers::ALT));
        match k.code {
            // Ctrl+Alt is AltGr on Windows layouts.
            KeyCode::Char(c) if !ctrl || alt => Some(c),
            KeyCode::Enter if !ctrl && !alt => Some('\n'),
            KeyCode::Tab if !ctrl && !alt => Some('\t'),
            _ => None,
        }
    }
    let Some(c) = text_of(&first) else { return vec![first] };
    let (mut text, mut keys, mut after) = (String::from(c), vec![first], None);
    while event::poll(Duration::from_millis(3)).unwrap_or(false) {
        let Ok(e) = event::read() else { break };
        if matches!(&e, Event::Key(k) if k.kind == KeyEventKind::Release) {
            continue;
        }
        match text_of(&e) {
            Some(c) => {
                text.push(c);
                keys.push(e);
            }
            None => {
                after = Some(e);
                break;
            }
        }
    }
    let lines = text.contains('\n') && text.trim_end_matches('\n').len() > 0;
    let mut out = if keys.len() >= 4 || (keys.len() >= 2 && lines) { vec![Event::Paste(text)] } else { keys };
    out.extend(after);
    out
}

struct Opts {
    model: String,
    effort: Option<String>,
    fast: bool,
    keepalive_min: u64,
    anthropic: bool,
    slim: bool,
}

enum Kind {
    User(String),
    Text(String),
    /// Reasoning: live while `end` is None, then one folded line.
    Think { text: String, start: Instant, end: Option<Instant> },
    Tool {
        id: String,
        name: String,
        input: Value,
        /// The model response the call came from.
        round: u64,
        /// Provider ID of the `batch` call it was unpacked from.
        batch: Option<String>,
        /// Not running: queued, awaiting approval, or never run (then `done` is set too).
        wait: Option<CallState>,
        /// Folded into its group's row unless tool output is expanded.
        grouped: bool,
        queued: Instant,
        start: Instant,
        dur: Option<Duration>,
        tail: String,
        done: Option<(bool, String)>,
    },
    Group { label: String, start: Instant, stats: GroupStats },
    Note(String),
    Error(String),
}

/// A mouse selection: (transcript line, display column) where it started and ends.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Select {
    anchor: (usize, usize),
    head: (usize, usize),
    dragging: bool,
}

impl Select {
    fn span(&self) -> ((usize, usize), (usize, usize)) {
        if self.anchor <= self.head { (self.anchor, self.head) } else { (self.head, self.anchor) }
    }

    /// The selected columns of transcript line `n`: from the first up to the second.
    fn columns(&self, n: usize) -> (usize, usize) {
        let ((s, from), (e, to)) = self.span();
        if !(s..=e).contains(&n) {
            return (0, 0);
        }
        (if n == s { from } else { 0 }, if n == e { to + 1 } else { usize::MAX })
    }
}

/// Where the transcript was drawn: first screen row, first transcript line, rows and width.
#[derive(Clone, Copy, Debug, Default)]
struct ViewMap {
    top: usize,
    start: usize,
    rows: usize,
    width: usize,
}

/// The transcript line kept at the top while scrolled away from the end: its entry, its place
/// among that entry's rows, how many there were, and the scroll position it stands for.
#[derive(Clone, Copy)]
struct Anchor {
    item: usize,
    line: usize,
    of: usize,
    scroll: usize,
}

/// What a group row shows, recomputed when one of its calls changes.
#[derive(Clone, Default, PartialEq)]
struct GroupStats {
    calls: usize,
    /// Finished, including failures.
    done: usize,
    failed: usize,
    /// Denied, skipped or cancelled.
    stopped: usize,
    /// Tool names with counts, in call order, when there is more than one.
    kinds: String,
    /// Run time of the calls added up: over the group's elapsed time, how much they overlapped.
    busy: Duration,
    /// When the last call settled.
    end: Option<Instant>,
}

fn task_label(it: &Item) -> Option<&str> {
    let Kind::Tool { name, input, .. } = &it.kind else { return None };
    Some(match name.as_str() {
        "read" | "grep" | "glob" | "map" | "symbol" => "Explore code",
        "edit" | "write" | "patch" | "files" => "Update files",
        "search" | "fetch" => "Research online",
        "bash" | "elevate" => {
            let cmd = input["command"].as_str().unwrap_or_default().trim_start();
            if ["cargo test", "cargo check", "cargo clippy", "npm test", "pytest", "go test"].iter().any(|p| cmd.starts_with(p)) {
                "Run checks"
            } else if cmd.starts_with("git ") {
                "Git operations"
            } else {
                "Run commands"
            }
        }
        other => other,
    })
}

fn group_stats<'a>(calls: impl Iterator<Item = &'a Kind>) -> GroupStats {
    let mut s = GroupStats::default();
    let mut kinds: Vec<(&str, usize)> = vec![];
    for k in calls {
        let Kind::Tool { name, wait, done, dur, .. } = k else { continue };
        s.calls += 1;
        s.busy += dur.unwrap_or_default();
        match kinds.iter_mut().find(|(n, _)| n == name) {
            Some((_, c)) => *c += 1,
            None => kinds.push((name, 1)),
        }
        match (wait, done) {
            (Some(CallState::Denied | CallState::Skipped | CallState::Cancelled), _) => s.stopped += 1,
            (_, Some((ok, _))) => {
                s.done += 1;
                s.failed += usize::from(!ok);
            }
            _ => {}
        }
    }
    if kinds.len() > 1 {
        s.kinds = sanitize_raw(&kinds.iter().map(|(n, c)| format!("{n} {c}")).collect::<Vec<_>>().join(", ")).into_owned();
    }
    s
}

fn state_text(st: &CallState) -> &str {
    match st {
        CallState::Queued(why) if !why.is_empty() => why,
        CallState::Queued(_) => "queued",
        CallState::Approval => "waiting for approval",
        CallState::Denied => "denied",
        CallState::Skipped => "skipped",
        CallState::Cancelled => "cancelled",
    }
}

/// Cached finalized paragraphs for O(1)-per-frame streaming markdown rendering.
struct StreamCache {
    prefix_lines: Vec<String>,
    prefix_bytes: usize,
    w: usize,
    expand: bool,
}

/// A transcript entry with its rendered rows, cached per width.
struct Item {
    kind: Kind,
    // Local click reverses the corresponding keyboard setting until the next global toggle.
    flipped: bool,
    lines: Vec<String>,
    w: usize,
    /// Bytes of streamed text revealed so far (smooths bursty streams).
    shown: usize,
    cache: Option<StreamCache>,
    /// When a call finished, while it still cools.
    done_at: Option<Instant>,
    /// When it appeared, for fading in.
    born: Option<Instant>,
}

impl Item {
    fn new(kind: Kind) -> Self {
        Item { kind, flipped: false, lines: vec![], w: 0, shown: usize::MAX, cache: None, done_at: None, born: Some(Instant::now()) }
    }

    /// For text that streams in: revealed progressively.
    fn streaming(kind: Kind) -> Self {
        Item { shown: 0, ..Item::new(kind) }
    }

    fn invalidate(&mut self) {
        self.w = 0;
        self.cache = None;
    }

    fn live(&self) -> bool {
        matches!(
            self.kind,
            Kind::Tool { done: None, .. } | Kind::Think { end: None, .. } | Kind::Group { stats: GroupStats { end: None, .. }, .. }
        )
    }

    fn animating(&self) -> bool {
        self.done_at.is_some()
    }

    fn text_len(&self) -> usize {
        match &self.kind {
            Kind::Text(t) | Kind::Think { text: t, .. } => t.len(),
            _ => 0,
        }
    }

    fn revealing(&self) -> bool {
        self.shown < self.text_len()
    }

    /// Whether there is anything to fold or unfold.
    fn folds(&self) -> bool {
        match &self.kind {
            Kind::Tool { wait, .. } => wait.is_none(),
            Kind::Group { .. } => true,
            Kind::Think { text, .. } => !text.trim().is_empty(),
            _ => false,
        }
    }
}

struct AskPrompt {
    req: AskReq,
    tx: mpsc::Sender<char>,
    shown_at: Instant,
    scroll: usize,
    /// Interactive selection: 0 = Yes, 1 = Always for session, 2 = No.
    sel: usize,
}

const GOAL_DONE: &str = "GOAL DONE";
const GOAL_BLOCKED: &str = "GOAL BLOCKED:";
/// Follow-up turns a `/goal` may use before it stops and asks.
const GOAL_MAX_TURNS: usize = 25;

/// Digits typed this soon after each other are one number.
const DIGIT_WINDOW: Duration = Duration::from_millis(1500);

/// A question from the model.
struct ReplyPrompt {
    q: tools::Question,
    /// The option picked; past the last one is the user's own answer.
    sel: usize,
    /// Digits that picked an option, which start an own answer if other text follows.
    digits: Option<(String, Instant)>,
    /// First rows shown of the question and of the options.
    scroll: usize,
    top: usize,
    /// Whether the picked option goes on above or below what is shown of the options.
    cut: (bool, bool),
    tx: mpsc::Sender<Option<String>>,
    shown_at: Instant,
}

impl ReplyPrompt {
    fn new(q: tools::Question, tx: mpsc::Sender<Option<String>>) -> Self {
        ReplyPrompt { q, sel: 0, digits: None, scroll: 0, top: 0, cut: (false, false), tx, shown_at: Instant::now() }
    }

    /// Whether the user writes the answer rather than picking one.
    fn own(&self) -> bool {
        self.sel >= self.q.options.len()
    }

    /// Passwords show as dots.
    fn secret(&self) -> bool {
        let low = self.q.text.to_lowercase();
        ["password", "passphrase", "passwort", "pin:", "token:", "secret:"].iter().any(|w| low.contains(w))
    }

    fn pick(&mut self, sel: usize) {
        (self.sel, self.digits, self.cut) = (sel, None, (false, false));
    }

    /// To the next option, after the rest of one that doesn't fit.
    fn step(&mut self, up: bool) {
        match (up, self.cut) {
            (true, (true, _)) => self.top = self.top.saturating_sub(1),
            (false, (_, true)) => self.top += 1,
            (true, _) => self.pick(self.sel.saturating_sub(1)),
            (false, _) => self.pick((self.sel + 1).min(self.q.options.len())),
        }
    }

    fn scroll(&mut self, up: bool, rows: usize) {
        self.scroll = if up { self.scroll.saturating_sub(rows) } else { self.scroll.saturating_add(rows) };
    }
}

/// Asks before atom exits what becomes of the background jobs.
struct ExitPrompt {
    /// 0 = keep them running, 1 = stop them, 2 = don't exit.
    sel: usize,
    shown_at: Instant,
}

struct Ui {
    cmd: mpsc::Sender<Cmd>,
    /// For background lookups (discovery, connection warm-up).
    cfg: Option<Config>,
    tx: Option<mpsc::Sender<Msg>>,
    detach: Arc<std::sync::atomic::AtomicU64>,
    /// ctrl+enter / alt+s messages the running turn hasn't taken yet.
    steer: Arc<Mutex<Vec<String>>>,
    auto: Arc<AtomicBool>,
    cancel: Arc<AtomicBool>,
    paused: Arc<AtomicBool>,
    pause_ack: Arc<AtomicBool>,
    o: Opts,
    stats: Stats,
    cwd: String,
    git_branch: Option<String>,
    items: Vec<Item>,
    /// Rows scrolled up from the bottom (0 = follow output), the most there can be, and how many
    /// more the view still has to glide.
    scroll: usize,
    scroll_max: usize,
    glide: f64,
    anchor: Option<Anchor>,
    /// A clicked entry, one of its rows and the view row that one stays on while it folds.
    hold: Option<(usize, usize, usize)>,
    last_h: usize,
    input: Vec<char>,
    cur: usize,
    kill_buf: String,
    sel: usize,
    menu_scroll: usize,
    dismissed_at: Option<usize>,
    hist: Vec<String>,
    hidx: usize,
    draft: String,
    running: bool,
    interrupted: bool,
    started: Instant,
    status: String,
    transient_status: Option<String>,
    ask: Option<AskPrompt>,
    /// The `ask` tool's question, queued follow-ups, and the draft set aside for it.
    reply: Option<ReplyPrompt>,
    reply_queue: VecDeque<ReplyPrompt>,
    set_aside: (Vec<char>, usize),
    queue: VecDeque<String>,
    /// `/goal`: the objective and how many follow-up turns it has used.
    goal: Option<(String, usize)>,
    prev: Vec<String>,
    prev_cursor: Option<(u16, u16, bool)>,
    /// Clear the terminal before the next frame; a resize repaints in place instead.
    wipe: bool,
    has_convo: bool,
    models: Vec<(String, Option<u64>)>,
    models_loading: bool,
    /// True while a CLI `-m` alias/model is waiting for initial model discovery to resolve it.
    pending_model: bool,
    providers: Vec<Provider>,
    models_asked: bool,
    session: String,
    /// Streamed text and reasoning this turn, for the live token counter.
    turn_chars: usize,
    last_reveal: Instant,
    /// When streamed text last grew on screen, and when each character just typed arrived.
    revealed_at: Option<Instant>,
    typed: Vec<Instant>,
    /// ctrl+o: show full reasoning of finished thinking blocks.
    expand: bool,
    /// ctrl+e (when input empty) / alt+e: expand tool outputs & diffs.
    expand_tools: bool,
    /// Loaded when the /resume picker opens.
    sessions: Vec<crate::agent::SessionInfo>,
    todos: Vec<(String, String)>,
    checkpoints: Vec<CheckpointSummary>,
    evidence: VerifiedLedger,
    panel: Option<Panel>,
    theme: String,
    /// What each mod's status command last said.
    mod_status: HashMap<String, String>,
    workspace: Option<String>,
    preview_at: Option<Instant>,
    reduced_motion: bool,
    /// The light being faded from, the one shown now for the model, and since when.
    light: (glow::Rgb, glow::Rgb, Option<Instant>),
    /// When the last turn ended: a ripple runs along the context rail.
    done_at: Option<Instant>,
    prev_w: usize,
    /// Calls the user asked to cancel that haven't stopped yet.
    stopping: Vec<String>,
    /// Text selected with the mouse in the transcript, and where the
    /// transcript sits on screen to map the mouse to it.
    select: Option<Select>,
    view_map: ViewMap,
    /// The entry and the row of it that each row of the view shows.
    view_rows: Vec<Option<(usize, usize)>>,
    /// The mouse, whether this window has the keyboard, and when the user last did anything.
    pointer: Pointer,
    focused: bool,
    touched: Instant,
    resized: Option<Instant>,
    /// Where the draft is on screen: its first row, the first line shown there and its width.
    composer: (usize, usize, usize),
    /// The agent's request config, a prompt being enhanced (draft, cancel),
    /// and the last rewrite (original, rewrite) so it can be undone.
    live: Option<Config>,
    enhancing: Option<(String, Arc<AtomicBool>)>,
    enhanced: Option<(String, String)>,
    /// Dictation, and how many recordings were sent off.
    voice: voice::Voice,
    voice_n: u64,
    discord: Option<discord::Presence>,
    /// Cached workspace file list for `@file` autocomplete.
    files: Vec<String>,
    files_loaded_at: Option<Instant>,
    files_loading: bool,
    /// Listing sessions reads many files (other tools' histories too): never on this thread.
    sessions_loading: bool,
    sessions_at: Option<Instant>,
    ctrl_c_at: Option<Instant>,
    /// Welcome screen 3D atom & orbital ignition entrance timer (reset on /clear), and how it turns.
    boot_at: Instant,
    spin: Spin,
    /// Auto-dismissing status micro-toast `(message, shown_at, is_warn)`.
    toast: Option<(String, Instant, bool)>,
    /// Pasted blocks and images held behind short placeholders in the input.
    pastes: HashMap<String, String>,
    images: HashMap<String, String>,
    next_image: usize,
    /// Emit a terminal/desktop alert when the agent is waiting on the user.
    notify_terminal: bool,
    /// Double-Esc quick rewind window when idle with checkpoints.
    esc_rewind_at: Option<Instant>,
    /// Popup menu slide-open transition timer & active menu category.
    menu_open_at: Option<Instant>,
    menu_kind: u8,
    /// Selected row and row count last drawn, and the row the selection just left.
    menu_trail: (usize, usize, Option<(usize, Instant)>),
    last_cache: Instant,
    last_conn: Instant,
    pings: u64,
    /// The background jobs that are running, by id and command.
    jobs: fn() -> Vec<(usize, String)>,
    leaving: Option<ExitPrompt>,
    /// The answer was to leave the jobs running.
    keep_jobs: bool,
    quit: bool,
}

impl Ui {
    fn new(
        cmd: mpsc::Sender<Cmd>,
        auto: Arc<AtomicBool>,
        cancel: Arc<AtomicBool>,
        paused: Arc<AtomicBool>,
        pause_ack: Arc<AtomicBool>,
        o: Opts,
        stats: Stats,
    ) -> Self {
        let hist: Vec<String> = std::fs::read_to_string(data_dir().join("history"))
            .unwrap_or_default()
            .lines()
            .filter_map(|l| serde_json::from_str(l).ok())
            .collect();
        let hist = hist[hist.len().saturating_sub(500)..].to_vec();
        let cwd = std::env::current_dir().map(|p| p.display().to_string()).unwrap_or_default();
        let home = config::home().display().to_string();
        let cwd = cwd.strip_prefix(&home).map_or(cwd.clone(), |r| format!("~{r}"));
        let light = glow::model_glow(&o.model);
        Ui {
            cmd,
            cfg: None,
            tx: None,
            detach: Arc::default(),
            steer: Arc::default(),
            auto,
            cancel,
            paused,
            pause_ack,
            o,
            stats,
            cwd,
            git_branch: None,
            items: vec![],
            scroll: 0,
            scroll_max: 0,
            glide: 0.0,
            anchor: None,
            hold: None,
            last_h: 24,
            input: vec![],
            cur: 0,
            kill_buf: String::new(),
            sel: 0,
            menu_scroll: 0,
            dismissed_at: None,
            hidx: hist.len(),
            hist,
            draft: String::new(),
            running: false,
            interrupted: false,
            started: Instant::now(),
            status: String::new(),
            transient_status: None,
            ask: None,
            reply: None,
            reply_queue: VecDeque::new(),
            set_aside: (vec![], 0),
            queue: VecDeque::new(),
            goal: None,
            prev: vec![],
            prev_cursor: None,
            wipe: true,
            has_convo: false,
            models: vec![],
            models_loading: false,
            pending_model: false,
            providers: vec![],
            models_asked: false,
            session: String::new(),
            turn_chars: 0,
            last_reveal: Instant::now(),
            revealed_at: None,
            typed: vec![],
            expand: false,
            expand_tools: false,
            sessions: vec![],
            todos: vec![],
            checkpoints: vec![],
            evidence: VerifiedLedger::default(),
            panel: None,
            theme: String::new(),
            mod_status: HashMap::new(),
            workspace: None,
            preview_at: None,
            reduced_motion: reduced_motion(&Value::Null),
            light: (light, light, None),
            done_at: None,
            prev_w: 0,
            stopping: vec![],
            select: None,
            view_map: ViewMap::default(),
            view_rows: vec![],
            pointer: Pointer::default(),
            focused: true,
            touched: Instant::now(),
            resized: None,
            composer: (0, 0, 1),
            live: None,
            enhancing: None,
            enhanced: None,
            voice: voice::Voice::Off,
            voice_n: 0,
            discord: None,
            files: vec![],
            files_loaded_at: None,
            files_loading: false,
            sessions_loading: false,
            sessions_at: None,
            ctrl_c_at: None,
            boot_at: Instant::now(),
            spin: Spin::new(),
            toast: None,
            pastes: HashMap::new(),
            images: HashMap::new(),
            next_image: 1,
            notify_terminal: false,
            esc_rewind_at: None,
            menu_open_at: None,
            menu_kind: 0,
            menu_trail: (0, 0, None),
            last_cache: Instant::now(),
            last_conn: Instant::now(),
            pings: 0,
            jobs: tools::running_jobs,
            leaving: None,
            keep_jobs: false,
            quit: false,
        }
    }

    /// A prompt has the keyboard.
    fn asking(&self) -> bool {
        self.leaving.is_some() || self.ask.is_some() || self.reply.is_some()
    }

    /// Quits, or first asks about background jobs that are still running.
    fn exit(&mut self) {
        if (self.jobs)().is_empty() {
            self.quit = true;
        } else {
            self.ctrl_c_at = None;
            self.leaving = Some(ExitPrompt { sel: 0, shown_at: Instant::now() });
        }
    }

    fn show_toast(&mut self, msg: impl Into<String>, warn: bool) {
        self.toast = Some((msg.into(), Instant::now(), warn));
    }

    fn current_menu_kind(&self) -> u8 {
        if self.asking() {
            return 0;
        }
        if self.input.first() == Some(&'/') {
            let s: String = self.input.iter().collect();
            if s.starts_with("/model ") {
                return 2;
            }
            if s.starts_with("/resume ") {
                return 3;
            }
            if s.starts_with("/undo ") || s.starts_with("/rewind ") {
                return 4;
            }
            if s.starts_with("/effort ") {
                return 5;
            }
            if s.starts_with("/copy ") {
                return 6;
            }
            if s.starts_with("/slim ") {
                return 8;
            }
            if !s.contains(char::is_whitespace) {
                return 1;
            }
            return 0;
        }
        if let Some((start, _, _)) = at_token(&self.input, self.cur) {
            if self.dismissed_at != Some(start) {
                return 7;
            }
        }
        0
    }

    fn sync_menu_anim(&mut self) {
        let k = self.current_menu_kind();
        if k == 0 {
            self.menu_kind = 0;
            self.menu_open_at = None;
        } else if k != self.menu_kind {
            self.menu_kind = k;
            self.menu_open_at = (!self.reduced_motion).then(Instant::now);
        }
    }

    fn discover(&mut self, explicit: bool) {
        let (Some(mut cfg), Some(tx)) = (self.cfg.clone(), self.tx.clone()) else { return };
        self.models_loading = true;
        let suppress_hint = self.pending_model;
        cfg.model = self.o.model.clone();
        thread::spawn(move || {
            let ev = |e| {
                let _ = tx.send(Msg::Ev(e));
            };
            // Every other provider lists its models in parallel, with a short timeout.
            let found = providers::all(&cfg);
            let on_default = providers::owner(&cfg.model, &found) == "default";
            ev(Ev::Providers(found.clone()));
            let others: Vec<_> = found
                .into_iter()
                .skip(1)
                .map(|p| {
                    let raw = cfg.raw.clone();
                    thread::spawn(move || {
                        let list = config::for_provider(&raw, &p)
                            .and_then(|c| crate::api::Api::new(c).models_within(Duration::from_secs(3)).ok());
                        (p.name, list.unwrap_or_default())
                    })
                })
                .collect();
            // The config's own models stay unprefixed, as before.
            let mut list = vec![];
            let mut ok = false;
            match crate::api::Api::new(cfg.clone()).models() {
                Ok(l) => {
                    if !suppress_hint && on_default {
                        if let Some(h) = crate::agent::model_hint(&cfg.model, &l) {
                            ev(Ev::Error(h));
                        }
                    }
                    list = l;
                    ok = true;
                }
                Err(e) if explicit => ev(Ev::Info(format!("model list unavailable: {e}"))),
                Err(_) => {}
            }
            for h in others {
                let (name, ms) = h.join().unwrap_or_default();
                list.extend(ms.into_iter().map(|m| crate::api::ModelInfo { id: format!("{name}:{}", m.id), ctx: m.ctx }));
            }
            if ok || !list.is_empty() {
                ev(Ev::Models(list));
            }
            let _ = tx.send(Msg::DiscoveryDone);
        });
    }

    /// Connect to the provider in use, and get its login ready, ahead of the next prompt.
    fn warm_conn(&mut self) {
        self.last_conn = Instant::now();
        if let Some(cfg) = self.live.clone().or_else(|| self.cfg.clone()) {
            thread::spawn(move || crate::api::Api::new(cfg).warm());
        }
    }

    fn ensure_sessions(&mut self) {
        if self.sessions_loading || self.sessions_at.is_some_and(|t| t.elapsed() < Duration::from_secs(10)) {
            return;
        }
        let cwd = std::env::current_dir().unwrap_or_default();
        let Some(tx) = self.tx.clone() else {
            self.sessions = crate::agent::list_sessions(&cwd);
            self.sessions_at = Some(Instant::now());
            return;
        };
        self.sessions_loading = true;
        thread::spawn(move || {
            let _ = tx.send(Msg::SessionsLoaded(crate::agent::list_sessions(&cwd)));
        });
    }

    fn ensure_files(&mut self) {
        if self.files_loading {
            return;
        }
        if self.files_loaded_at.is_some_and(|t| t.elapsed() < Duration::from_secs(15)) {
            return;
        }
        let Some(tx) = self.tx.clone() else { return };
        self.files_loading = true;
        let cwd = std::env::current_dir().unwrap_or_default();
        thread::spawn(move || {
            let list = tools::list_workspace_files(&cwd, 2000);
            let _ = tx.send(Msg::FilesLoaded(list));
        });
    }

    /// Save a clipboard image on a background thread and send its path back.
    fn paste_image(&mut self) {
        let Some(tx) = self.tx.clone() else { return };
        thread::spawn(move || {
            let grab_raw = |cmd: &str, args: &[&str]| {
                std::process::Command::new(cmd)
                    .args(args)
                    .stderr(std::process::Stdio::null())
                    .output()
                    .ok()
                    .filter(|o| o.status.success())
                    .map(|o| o.stdout)
            };
            let grab = |cmd: &str, args: &[&str]| {
                std::process::Command::new(cmd)
                    .args(args)
                    .stderr(std::process::Stdio::null())
                    .output()
                    .ok()
                    .filter(|o| o.status.success() && crate::media::sniff(&o.stdout).is_some())
                    .map(|o| o.stdout)
            };
            let wsl_ps = "Add-Type -AssemblyName System.Windows.Forms; $i = [Windows.Forms.Clipboard]::GetImage(); if ($i) { $m = New-Object IO.MemoryStream; $i.Save($m, [Drawing.Imaging.ImageFormat]::Png); [Convert]::ToBase64String($m.ToArray()) }";
            let img = if cfg!(target_os = "macos") {
                grab("pngpaste", &["-"]).or_else(|| {
                    grab_raw("osascript", &["-e", "the clipboard as «class PNGf»"]).and_then(|o| {
                        let s = String::from_utf8_lossy(&o);
                        let hex = s.trim().strip_prefix("«data PNGf")?.strip_suffix('»')?.to_string();
                        (0..hex.len())
                            .step_by(2)
                            .map(|i| u8::from_str_radix(hex.get(i..i + 2)?, 16).ok())
                            .collect::<Option<Vec<u8>>>()
                    })
                })
            } else if cfg!(windows) {
                grab_raw("powershell", &["-NoProfile", "-STA", "-Command", wsl_ps])
                    .and_then(|o| crate::media::unbase64(String::from_utf8_lossy(&o).trim()))
            } else {
                grab("wl-paste", &["--no-newline", "--type", "image/png"])
                    .or_else(|| grab("xclip", &["-selection", "clipboard", "-t", "image/png", "-o"]))
                    .or_else(|| grab("xsel", &["--clipboard", "--output"]))
                    .or_else(|| {
                        let is_wsl = std::env::var_os("WSL_DISTRO_NAME").is_some()
                            || std::fs::read_to_string("/proc/version")
                                .map(|v| v.to_lowercase().contains("microsoft"))
                                .unwrap_or(false);
                        if !is_wsl {
                            return None;
                        }
                        grab_raw("powershell.exe", &["-NoProfile", "-STA", "-Command", wsl_ps])
                            .and_then(|o| crate::media::unbase64(String::from_utf8_lossy(&o).trim()))
                    })
            }
            .filter(|b| crate::media::sniff(b).is_some());

            let res = match img {
                None => Err("no image in the clipboard (paste text with your terminal's paste key)".into()),
                Some(bytes) => {
                    let dir = data_dir().join("pastes");
                    let p = dir.join(format!("paste-{}.png", config::now_ms()));
                    match std::fs::create_dir_all(&dir).and_then(|_| config::write_private(&p, &bytes)) {
                        Ok(_) => Ok(p.display().to_string()),
                        Err(_) => Err("could not save the pasted image".into()),
                    }
                }
            };
            let _ = tx.send(Msg::ImagePasted(res));
        });
    }

    fn simulate(&mut self, rates: [u64; 6], duration: Duration) {
        self.items.push(Item::new(Kind::User("/selftest · fake model tool simulation".into())));
        self.items.push(Item::new(Kind::Text("Fake model: calling fake_tool; results are simulated locally.\n".into())));
        self.running = true;
        let Some(tx) = self.tx.clone() else { return };
        thread::spawn(move || {
            for target in rates {
                let count = target.saturating_mul(duration.as_secs().max(1));
                let start = Instant::now();
                let mut completed = 0u64;
                while completed < count {
                    completed += 1;
                    let deadline = start + Duration::from_nanos((completed as u128 * 1_000_000_000 / target.max(1) as u128) as u64);
                    while Instant::now() < deadline { thread::yield_now(); }
                }
                let elapsed = start.elapsed();
                let _ = tx.send(Msg::SelftestLine(format!("Fake model → fake_tool × {count} → {count} simulated results · target {target} TPS · measured {:.0} TPS · {elapsed:.2?}\n", count as f64 / elapsed.as_secs_f64()), false));
            }
            let _ = tx.send(Msg::SelftestLine("Selftest complete · no model API or network calls.\n".into(), true));
        });
    }

    fn send(&self, c: Cmd) {
        let _ = self.cmd.send(c);
    }

    fn note(&mut self, s: impl Into<String>) {
        self.items.push(Item::new(Kind::Note(s.into())));
    }

    fn open_think(&mut self) {
        if !matches!(self.items.last(), Some(Item { kind: Kind::Think { end: None, .. }, .. })) {
            self.items.push(Item::streaming(Kind::Think { text: String::new(), start: Instant::now(), end: None }));
        }
    }

    fn close_think(&mut self) {
        if let Some(it) = self.items.last_mut() {
            if let Kind::Think { end: e @ None, .. } = &mut it.kind {
                *e = Some(Instant::now());
                it.invalidate();
                it.shown = usize::MAX;
            }
        }
    }

    fn tool(&mut self, id: &str) -> Option<&mut Item> {
        self.items.iter_mut().rev().find(|it| matches!(&it.kind, Kind::Tool { id: i, .. } if i == id))
    }

    /// Show a call that has started (`state` None) or is not running, keeping
    /// one row per call in the order the model made them.
    fn call(&mut self, round: u64, id: String, name: String, input: Value, batch: Option<String>, state: Option<CallState>) {
        let now = Instant::now();
        let settled = |st: &CallState| matches!(st, CallState::Denied | CallState::Skipped | CallState::Cancelled);
        let at = self.items.iter().rposition(|it| matches!(&it.kind, Kind::Tool { id: i, round: r, .. } if *i == id && *r == round));
        match at {
            Some(at) => {
                let it = &mut self.items[at];
                if let Kind::Tool { wait, start, done, batch: b, .. } = &mut it.kind {
                    if b.is_none() {
                        *b = batch;
                    }
                    match &state {
                        None => *start = now,
                        Some(st) if settled(st) => *done = Some((false, state_text(st).into())),
                        Some(_) => {}
                    }
                    *wait = state;
                }
                it.invalidate();
            }
            None => {
                let done = state.as_ref().filter(|st| settled(st)).map(|st| (false, state_text(st).to_string()));
                self.items.push(Item::new(Kind::Tool {
                    id,
                    name,
                    input,
                    round,
                    batch,
                    wait: state,
                    grouped: false,
                    queued: now,
                    start: now,
                    dur: None,
                    tail: String::new(),
                    done,
                }));
            }
        }
        self.regroup(at.unwrap_or(self.items.len() - 1));
    }

    /// Show a saved conversation: text, and calls grouped as they were made.
    fn restore(&mut self, history: Vec<Past>) {
        for p in history {
            match p {
                Past::Said(role, t) => self.items.push(Item::new(match role {
                    "user" => Kind::User(t),
                    "assistant" => Kind::Text(t),
                    _ => Kind::Note(t),
                })),
                Past::Call { round, id, name, input, result: None } => self.call(round, id, name, input, None, Some(CallState::Skipped)),
                Past::Call { round, id, name, input, result: Some(r) } => {
                    self.items.push(Item::new(Kind::Tool {
                        id,
                        name,
                        input,
                        round,
                        batch: None,
                        wait: None,
                        grouped: false,
                        queued: Instant::now(),
                        start: Instant::now(),
                        dur: None,
                        tail: String::new(),
                        done: Some(r),
                    }));
                    self.regroup(self.items.len() - 1);
                }
            }
        }
    }

    // A task can span rounds, but not another activity or message.
    fn regroup(&mut self, at: usize) {
        let Some(label) = task_label(&self.items[at]) else { return };
        let same = |it: &&Item| task_label(it) == Some(label);
        let first = at - self.items[..at].iter().rev().take_while(same).count();
        let end = at + self.items[at..].iter().take_while(same).count();
        if end - first < 2 {
            return;
        }
        let mut members = first..end;
        let head = if first > 0 && matches!(self.items[first - 1].kind, Kind::Group { .. }) {
            first - 1
        } else {
            let start = match &self.items[first].kind {
                Kind::Tool { queued, .. } => *queued,
                _ => Instant::now(),
            };
            let label = sanitize_raw(label).into_owned();
            self.items.insert(first, Item::new(Kind::Group { label, start, stats: GroupStats::default() }));
            // What the view and the mouse point at moves down with the entries below.
            let shift = |i: &mut usize| *i += usize::from(*i >= first);
            self.anchor.iter_mut().for_each(|a| shift(&mut a.item));
            self.hold.iter_mut().for_each(|h| shift(&mut h.0));
            self.pointer.moved_down(shift);
            members = first + 1..end + 1;
            first
        };
        for m in members.clone() {
            if let Kind::Tool { grouped: g @ false, .. } = &mut self.items[m].kind {
                *g = true;
                self.items[m].invalidate();
            }
        }
        let mut stats = group_stats(self.items[members].iter().map(|it| &it.kind));
        if let Kind::Group { stats: old, .. } = &mut self.items[head].kind {
            if stats.done + stats.stopped == stats.calls {
                stats.end = old.end.filter(|_| old.calls == stats.calls).or_else(|| Some(Instant::now()));
            }
            if *old != stats {
                *old = stats;
                self.items[head].invalidate();
            }
        }
    }

    // ---- timers: spinner, cache keep-alive ----

    fn ping_due(&self) -> Option<Instant> {
        let max = self.o.keepalive_min * 60 / PING_EVERY.as_secs();
        (self.o.anthropic && self.has_convo && self.pings < max).then(|| self.last_cache + PING_EVERY)
    }

    /// Someone is there: this window was used lately.
    fn attended(&self) -> bool {
        self.touched.elapsed() < WELCOME_IDLE
    }

    /// How long until the screen changes by itself: the pace of the fastest thing that moves, or
    /// the end of something shown for a while. None waits for the next event.
    fn wake(&self) -> Option<Duration> {
        let ms = Duration::from_millis;
        let mut soonest: Option<Duration> = None;
        let mut consider = |d: Duration| soonest = Some(soonest.map_or(d, |cur| cur.min(d)));
        let since = |t: Option<Instant>, d: Duration| t.is_some_and(|t| t.elapsed() < d);
        let chat = self.panel.is_none();
        if !self.reduced_motion {
            let welcome = chat && self.items.is_empty();
            // Things on their way from one place or colour to another.
            let moving = since(self.light.2, glow::FADE)
                || since(self.done_at, glow::RIPPLE)
                || matches!(&self.panel, Some(Panel::Lottery(l)) if l.moving())
                || welcome && self.boot_at.elapsed().as_secs() < WELCOME_SECS
                || chat && (self.glide != 0.0 || self.shining() || self.menu_open_at.is_some() || self.menu_trail.2.is_some() || self.items.iter().any(Item::revealing));
            if moving {
                return Some(FRAME);
            }
            if welcome && (self.attended() || self.spin.moving()) {
                consider(CALM);
            }
            if chat && self.items.iter().any(Item::animating) {
                consider(CALM);
            }
            if let Some(d) = self.pointer.wake() {
                consider(d);
            }
        }
        if self.running || self.transient_status.is_some() || self.items.iter().any(Item::live) {
            let waiting = self.ask.is_some() || self.reply.is_some();
            consider(match () {
                // Only the seconds go on while atom waits for an answer.
                _ if waiting => ms(1000),
                _ if self.reduced_motion || !chat => ms(500),
                _ => CALM,
            });
        }
        if !matches!(self.voice, voice::Voice::Off) {
            consider(ms(if self.reduced_motion { 500 } else { 80 }));
        }
        if self.workspace.as_ref().is_some_and(|p| !p.is_empty()) {
            consider(ms(750));
        }
        for (at, lasts) in [
            (self.ctrl_c_at, CTRL_C_WINDOW),
            (self.toast.as_ref().map(|t| t.1), TOAST_DURATION),
            (self.esc_rewind_at, ESC_REWIND_WINDOW),
            (self.resized, RESIZE_NOTE),
        ] {
            if let Some(t) = at {
                consider(lasts.saturating_sub(t.elapsed()).max(ms(10)));
            }
        }
        // The mouse is held past an edge of the transcript: the selection goes on growing.
        if self.pulling().is_some() {
            consider(ms(40));
        }
        if crate::agent::background_running() || crate::agent::news().has_news() {
            consider(ms(500));
        }
        if !self.running {
            if let Some(t) = self.ping_due() {
                consider(t.saturating_duration_since(Instant::now()));
            }
        }
        soonest
    }

    fn clear_rewind_hint(&mut self) {
        if self.esc_rewind_at.take().is_some()
            && self.toast.as_ref().is_some_and(|(m, _, _)| m.contains("press Esc again"))
        {
            self.toast = None;
        }
    }

    /// What is due by the clock; true when it changed something on screen.
    fn tick(&mut self) -> bool {
        let entries = self.items.len();
        let mut over = false;
        if self.ctrl_c_at.is_some_and(|t| t.elapsed() >= CTRL_C_WINDOW) {
            (self.ctrl_c_at, over) = (None, true);
        }
        if self.toast.as_ref().is_some_and(|(_, t, _)| t.elapsed() >= TOAST_DURATION) {
            (self.toast, over) = (None, true);
        }
        if self.esc_rewind_at.is_some_and(|t| t.elapsed() >= ESC_REWIND_WINDOW) {
            self.clear_rewind_hint();
            over = true;
        }
        if self.resized.is_some_and(|t| t.elapsed() >= RESIZE_NOTE) {
            (self.resized, over) = (None, true);
        }
        if let Some(at) = self.pulling() {
            self.drag(at);
            over = true;
        }
        over |= self.voice_tick();
        // Teammates' messages and reports, one short line each.
        for n in crate::team::ui_notes() {
            self.note(n);
        }
        // Background work finished while idle: the model goes on with it, unless the user is leaving.
        if !self.running && self.has_convo && self.leaving.is_none() {
            let news = crate::agent::news();
            if news.has_news() {
                if let Some(summary) = news.news_detail() {
                    self.note(format!("background work finished ({summary}); the model continues"));
                } else {
                    self.note("background work finished; the model continues");
                }
                self.begin("thinking");
                self.send(Cmd::Wake);
                return true;
            }
        }
        if !self.running && self.ping_due().is_some_and(|t| Instant::now() >= t) {
            self.send(Cmd::Ping);
            self.last_cache = Instant::now();
            self.pings += 1;
        }
        over || self.items.len() != entries
    }

    /// First keystroke after a pause: reconnect, and re-warm an expired
    /// cache while the user is still typing.
    fn prewarm(&mut self) {
        if self.running {
            return;
        }
        if self.o.anthropic && self.o.keepalive_min > 0 && self.has_convo && self.last_cache.elapsed() > PING_EVERY {
            self.send(Cmd::Warm(true));
            self.last_cache = Instant::now();
            self.last_conn = Instant::now();
        } else if self.last_conn.elapsed() > Duration::from_secs(30) {
            self.warm_conn();
        }
    }

    // ---- events ----

    /// Takes in one message and says how soon the screen has to show it.
    fn handle(&mut self, m: Msg) -> Pace {
        match m {
            Msg::Preview(at, result, reply) => self.finish_preview(at, result, reply),
            Msg::Ev(Ev::TextStart) => {
                // The words are right behind it: a frame of its own would only hold them up.
                self.on_ev(Ev::TextStart);
                return Pace::Still;
            }
            Msg::Ev(e) => self.on_ev(e),
            Msg::ModSays(line, warn) => {
                if line.trim().is_empty() {
                    return Pace::Still;
                }
                self.show_toast(trunc(&sanitize_raw(&line), 120), warn);
            }
            Msg::ModStatus(id, text) => {
                let text = trunc(&sanitize_raw(&text), 60);
                if self.mod_status.insert(id, text.clone()).unwrap_or_default() == text {
                    return Pace::Still;
                }
            }
            Msg::SelftestLine(line, done) => {
                self.items.push(Item::new(Kind::Text(line)));
                if done { self.running = false; self.status = "selftest complete".into(); }
            }
            Msg::InputLost => self.quit = true,
            Msg::Term(Event::Key(k)) if k.kind != KeyEventKind::Release => {
                // Like the terminal's own pointer, the light around it goes out while typing.
                self.focus(true);
                self.pointer.at = None;
                let was = (self.input.len(), self.cur);
                self.on_key(k);
                self.strike(was);
                return Pace::Now;
            }
            Msg::Term(Event::Paste(s)) => {
                let was = (self.input.len(), self.cur);
                self.paste(&s);
                self.strike(was);
                return Pace::Now;
            }
            Msg::Term(Event::Mouse(m)) => return self.on_mouse(m),
            Msg::Term(e @ (Event::FocusGained | Event::FocusLost)) => self.focus(e == Event::FocusGained),
            Msg::Term(Event::Resize(..)) => {
                self.select = None;
                // The terminal may have moved what was on it: every row is written again, in place.
                self.prev.clear();
                self.prev_cursor = None;
                (self.resized, self.done_at) = (Some(Instant::now()), Some(Instant::now()));
            }
            Msg::Term(_) => return Pace::Still,
            Msg::ImagePasted(Ok(path)) => {
                if self.reply.is_some() {
                    return Pace::Still;
                }
                self.ctrl_c_at = None;
                self.clear_rewind_hint();
                let tok = self.store_image(path);
                self.insert_token(&tok);
            }
            Msg::ImagePasted(Err(e)) => self.note(e),
            Msg::Enhanced(draft, res) => self.enhanced(draft, res),
            Msg::Heard(n, res) => self.heard(n, res),
            Msg::SessionsLoaded(list) => {
                self.sessions_loading = false;
                self.sessions_at = Some(Instant::now());
                self.sessions = list;
                if self.sessions.is_empty() && self.input.iter().collect::<String>() == "/resume " {
                    self.note("no saved sessions in this directory yet");
                }
            }
            Msg::FilesLoaded(list) => {
                self.files = list;
                self.files_loaded_at = Some(Instant::now());
                self.files_loading = false;
            }
            Msg::DiscoveryDone => {
                self.models_loading = false;
                self.pending_model = false;
            }
        }
        Pace::Soon
    }

    fn paste(&mut self, s: &str) {
        if self.leaving.is_some() {
            return;
        }
        if let Some(panel) = &mut self.panel {
            match panel {
                Panel::Settings { edit: Some(text), .. } => text.push_str(&sanitize_reply_paste(s)),
                Panel::History { query, selected } | Panel::Palette { query, selected, .. } | Panel::Settings { query, selected, .. } => {
                    query.push_str(&sanitize_reply_paste(s));
                    *selected = 0;
                }
                _ => {}
            }
            return;
        }
        if self.ask.is_some() {
            return;
        }
        if let Some(rp) = &self.reply {
            // One line: a break in a password is no part of it, elsewhere it parts words.
            let gap = if rp.secret() { "" } else { " " };
            let lines: Vec<&str> = s.split(['\r', '\n']).filter(|l| !l.is_empty()).collect();
            return self.type_reply(&sanitize_reply_paste(&lines.join(gap)));
        }
        self.ctrl_c_at = None;
        self.clear_rewind_hint();
        let clean = sanitize_paste(s);
        let body = clean.trim_end_matches('\n');
        let lines = body.lines().count().max(1);
        let chars = body.chars().count();
        if chars > 400 || (clean.contains('\n') && (lines >= 3 || chars > 200)) {
            let tok = self.store_paste(body);
            self.insert_token(&tok);
        } else {
            self.splice_input(&clean);
        }
    }

    fn on_ev(&mut self, e: Ev) {
        match e {
            Ev::Waiting => {
                self.close_think();
                self.transient_status = None;
                self.status = "waiting for model".into();
            }
            Ev::Status(s) => {
                let clean = sanitize_raw(&s).trim().to_string();
                self.transient_status = if clean.is_empty() { None } else { Some(clean) };
            }
            Ev::TextStart => {
                self.close_think();
                self.transient_status = None;
                self.items.push(Item::streaming(Kind::Text(String::new())));
                self.status = "writing".into();
                self.last_cache = Instant::now();
            }
            Ev::Text(t) => {
                self.turn_chars += t.len();
                self.transient_status = None;
                if let Some(Item { kind: Kind::Text(s), w, .. }) = self.items.last_mut() {
                    s.push_str(&t);
                    *w = 0;
                } else {
                    self.items.push(Item::streaming(Kind::Text(t)));
                }
            }
            Ev::Thinking => {
                self.open_think();
                self.transient_status = None;
                self.status = "thinking".into();
                self.last_cache = Instant::now();
            }
            Ev::Reasoning(t) => {
                self.turn_chars += t.len();
                self.transient_status = None;
                self.open_think();
                if let Some(Item { kind: Kind::Think { text, .. }, w, .. }) = self.items.last_mut() {
                    text.push_str(&t);
                    *w = 0;
                }
            }
            Ev::ToolGen(n) => {
                self.close_think();
                self.transient_status = None;
                self.status = format!("writing {n} call");
                self.last_cache = Instant::now();
            }
            Ev::Args(n) => {
                self.turn_chars += n;
                self.transient_status = None;
            }
            Ev::Tool { round, id, name, input } => {
                self.close_think();
                self.transient_status = None;
                self.status = format!("{name} {}", sanitize_raw(&tools::summary(&name, &input)));
                self.fire("tool_start", &name, "");
                self.call(round, id, name, input, None, None);
            }
            Ev::Call { round, id, name, input, batch, state } => {
                self.close_think();
                self.call(round, id, name, input, batch, Some(state));
            }
            Ev::ToolTail { id, text } => {
                if let Some(Item { kind: Kind::Tool { tail, .. }, .. }) = self.tool(&id) {
                    *tail = text;
                }
            }
            Ev::ToolOut { id, ok, out } => {
                if let Some(Item { kind: Kind::Tool { name, .. }, .. }) = self.tool(&id) {
                    let name = name.clone();
                    self.fire("tool_end", &name, "");
                }
                let motion_off = self.reduced_motion;
                self.stopping.retain(|s| *s != id);
                if let Some(at) = self.items.iter().rposition(|it| matches!(&it.kind, Kind::Tool { id: i, .. } if i == &id)) {
                    let it = &mut self.items[at];
                    if let Kind::Tool { start, dur, done, wait, .. } = &mut it.kind {
                        *dur = Some(start.elapsed());
                        *done = Some((ok, out));
                        *wait = None;
                    }
                    it.done_at = (!motion_off).then(Instant::now);
                    it.invalidate();
                    self.regroup(at);
                }
                self.status = "thinking".into();
            }
            Ev::Ask(req, tx) => {
                self.panel = None;
                self.status = "waiting for approval".into();
                self.fire("ask", "", &req.summary);
                self.ask = Some(AskPrompt { req, tx, shown_at: Instant::now(), scroll: 0, sel: 0 });
                self.notify_user("atom · approval needed", "the model is waiting for your approval");
            }
            Ev::Input(q, tx) => {
                self.panel = None;
                let rp = ReplyPrompt::new(q, tx);
                if self.reply.is_none() {
                    self.status = "waiting for your input".into();
                    self.set_aside = (std::mem::take(&mut self.input), self.cur);
                    self.cur = 0;
                    let preview = sanitize_raw(rp.q.text.lines().next().unwrap_or("").trim());
                    let body = if preview.is_empty() {
                        "the model is asking you a question".to_string()
                    } else {
                        format!("the model asks: {}", trunc(&preview, 100))
                    };
                    self.notify_user("atom · question", &body);
                    self.reply = Some(rp);
                } else {
                    self.reply_queue.push_back(rp);
                }
            }
            Ev::Stats(s) => self.stats = s,
            Ev::Todos(t) => self.todos = t,
            Ev::Checkpoints(c) => self.checkpoints = c,
            Ev::Verified(v) => self.evidence = v,
            Ev::State(s) => {
                self.o.model = s.model;
                self.o.effort = s.effort;
                self.o.fast = s.fast;
                self.o.anthropic = s.anthropic;
                self.o.slim = s.slim;
                if let Some(c) = s.cfg {
                    let moved = self.live.as_ref().is_some_and(|l| (l.auth, &l.base_url) != (c.0.auth, &c.0.base_url));
                    self.live = Some((*c.0).clone());
                    if moved && !self.running {
                        self.warm_conn();
                    }
                }
            }
            Ev::Session { id, history, forked } => {
                self.session = id;
                self.goal = None;
                if forked {
                    self.has_convo = true;
                } else {
                    self.items.clear();
                    (self.scroll, self.glide, self.anchor, self.hold, self.select) = (0, 0.0, None, None, None);
                    self.has_convo = !history.is_empty();
                    self.evidence = VerifiedLedger::default();
                    if history.is_empty() {
                        (self.boot_at, self.spin) = (Instant::now(), Spin::new());
                    }
                    self.restore(history);
                    self.fire("session_start", "", "");
                }
            }
            Ev::Providers(list) => {
                self.providers = list.clone();
                self.send(Cmd::Providers(list));
            }
            Ev::Models(list) => {
                self.models_loading = false;
                self.pending_model = false;
                self.models = list.iter().map(|m| (m.id.clone(), m.ctx)).collect();
                self.send(Cmd::SetModels(list));
            }
            Ev::Model(m) => {
                self.pending_model = false;
                self.note(format!("model → {m}"));
                self.o.model = m;
            }
            Ev::Present(view, reply) => self.present(view, reply),
            Ev::Inspect(text)=>{
                if !self.asking() {
                    self.panel=Some(Panel::View{title:"Context".into(),rows:preview::plain(&text,preview::columns()),top:0});
                }
            }
            Ev::Info(s) => {
                if s == "new session" && self.items.is_empty() {
                    self.show_toast("new session started", false);
                } else {
                    self.note(s);
                }
            }
            Ev::Steered(t) => {
                self.close_think();
                self.items.push(Item::new(Kind::User(t)));
            }
            Ev::Error(s) => {
                self.close_think();
                self.transient_status = None;
                self.fire("error", "", &s);
                self.items.push(Item::new(Kind::Error(s)));
            }
            Ev::Done => {
                self.done_at = Some(Instant::now());
                let reply = self.items.iter().rev().take_while(|it| !matches!(it.kind, Kind::User(_)));
                let reply = reply.filter_map(|it| if let Kind::Text(t) = &it.kind { Some(t.clone()) } else { None }).next().unwrap_or_default();
                self.fire("turn_end", "", &reply);
                self.close_think();
                // Calls still waiting when the turn ends never ran.
                let st = if self.interrupted { CallState::Cancelled } else { CallState::Skipped };
                let mut changed = vec![];
                for (at, it) in self.items.iter_mut().enumerate() {
                    if let Kind::Tool { wait: wait @ Some(_), done: done @ None, .. } = &mut it.kind {
                        *done = Some((false, state_text(&st).into()));
                        *wait = Some(st.clone());
                        changed.push(at);
                        it.invalidate();
                    }
                }
                for at in changed.into_iter().rev() {
                    self.regroup(at);
                }
                self.running = false;
                self.transient_status = None;
                self.ask = None;
                self.drop_questions();
                self.has_convo = true;
                self.pings = 0;
                self.last_cache = Instant::now();
                self.last_conn = Instant::now();
                let was_interrupted = std::mem::replace(&mut self.interrupted, false);
                let mut batch = std::mem::take(&mut *self.steer.lock().unwrap());
                if !was_interrupted {
                    batch.extend(self.queue.drain(..));
                }
                if !batch.is_empty() {
                    self.start(batch.join("\n\n"));
                } else if self.goal.is_some() {
                    self.goal_step(was_interrupted);
                } else if was_interrupted && !self.queue.is_empty() {
                    let n = self.queue.len();
                    self.note(format!(
                        "{n} queued message{} kept (ctrl+x to edit, ctrl+enter or alt+s to send)",
                        if n == 1 { "" } else { "s" }
                    ));
                }
            }
        }
    }

    /// Popup entries for the input: slash commands, model/effort/resume/undo pickers, and `@file` fuzzy picker.
    fn menu(&self) -> Vec<Entry> {
        if self.asking() {
            return vec![];
        }
        let entry = |label: String, desc: String, run: bool| Entry {
            label,
            desc,
            run,
            replace: None,
            placeholder: false,
        };
        let placeholder = |msg: &str| Entry {
            label: msg.into(),
            desc: String::new(),
            run: false,
            replace: None,
            placeholder: true,
        };

        if self.input.first() == Some(&'/') {
            let s: String = self.input.iter().collect();
            if let Some((prefix, query)) = s.split_once(' ').filter(|(p, _)| matches!(*p, "/plugins" | "/mods")) {
                return crate::mods::ACTIONS.iter()
                    .filter(|(op, _, _)| op.starts_with(query))
                    .map(|(op, desc, arg)| entry(format!("{prefix} {op}{}", if *arg { " " } else { "" }), desc.to_string(), !arg))
                    .collect();
            }
            if let Some(q) = s.strip_prefix("/model ").map(str::trim) {
                if self.models.is_empty() && self.models_loading {
                    return vec![placeholder("loading models…")];
                }
                let q = q.to_lowercase();
                let bare = |id: &str| providers::split(id, &self.providers).1.to_string();
                let home = self
                    .cfg
                    .as_ref()
                    .map(|c| c.base_url.split("://").nth(1).unwrap_or(&c.base_url).split('/').next().unwrap_or("").to_string());
                let mut list: Vec<(String, &str, Option<u64>, bool)> = self
                    .models
                    .iter()
                    .filter(|(id, _)| id.to_lowercase().contains(&q))
                    .map(|(id, ctx)| {
                        let owner = providers::owner(id, &self.providers);
                        let b = bare(id);
                        let dup = owner != "default" && self.models.iter().any(|(o, _)| o != id && bare(o) == b);
                        (if dup { id.clone() } else { b }, owner, *ctx, *id == self.o.model)
                    })
                    .collect();
                list.sort_by(|a, b| (!a.3, a.0.to_lowercase()).cmp(&(!b.3, b.0.to_lowercase())));
                let mut m: Vec<Entry> = list
                    .into_iter()
                    .map(|(name, owner, ctx, cur)| {
                        let mut d = if owner == "default" {
                            home.clone().filter(|h| !h.is_empty()).unwrap_or_else(|| "default".into())
                        } else {
                            owner.to_string()
                        };
                        if let Some(c) = ctx {
                            d += &format!(" · {} context", k(c));
                        }
                        if cur {
                            d += " · current";
                        }
                        entry(format!("/model {name}"), d, true)
                    })
                    .collect();
                m.sort_by_key(|e| e.label != format!("/model {q}"));
                return m;
            }
            if let Some(q) = s.strip_prefix("/resume ").map(|q| q.trim().to_lowercase()) {
                return self
                    .sessions
                    .iter()
                    .filter(|x| x.title.to_lowercase().contains(&q) || x.id.contains(&q))
                    .map(|x| {
                        let cur = if x.id == self.session { " · current" } else { "" };
                        let title = sanitize_raw(&x.title);
                        entry(format!("/resume {}", x.id), format!("{}{cur} · {title}", x.age), true)
                    })
                    .collect();
            }
            if let Some((prefix, q)) = s
                .strip_prefix("/undo ")
                .map(|q| ("undo", q.trim().to_lowercase()))
                .or_else(|| s.strip_prefix("/rewind ").map(|q| ("rewind", q.trim().to_lowercase())))
            {
                if self.checkpoints.is_empty() {
                    return vec![placeholder("no checkpoints yet")];
                }
                return self
                    .checkpoints
                    .iter()
                    .rev()
                    .filter(|cp| {
                        q.is_empty()
                            || cp.id.to_string().contains(&q)
                            || cp.label.to_lowercase().contains(&q)
                            || cp.files.iter().any(|f| f.to_lowercase().contains(&q))
                    })
                    .map(|cp| {
                        let nf = cp.files.len();
                        let label = sanitize_raw(&cp.label);
                        entry(
                            format!("/{prefix} {}", cp.id),
                            format!("{nf} file{} · {}", if nf == 1 { "" } else { "s" }, trunc(&label, 52)),
                            true,
                        )
                    })
                    .collect();
            }
            if let Some(q) = s.strip_prefix("/theme ").map(str::trim) {
                let mods = crate::mods::session();
                return std::iter::once("default")
                    .chain(mods.themes.keys().map(String::as_str))
                    .filter(|t| t.contains(q))
                    .map(|t| entry(format!("/theme {t}"), if t == self.theme { "current" } else { "" }.into(), true))
                    .collect();
            }
            if let Some(q) = s.strip_prefix("/effort ").map(str::trim) {
                return EFFORTS
                    .iter()
                    .filter(|(e, _)| e.starts_with(q))
                    .map(|(e, d)| entry(format!("/effort {e}"), d.to_string(), true))
                    .collect();
            }
            if let Some(q) = s.strip_prefix("/slim ").map(str::trim) {
                let q = q.to_lowercase();
                return SLIM_MODES
                    .iter()
                    .filter(|(m, _)| m.starts_with(&q))
                    .map(|(m, d)| entry(format!("/slim {m}"), d.to_string(), true))
                    .collect();
            }
            if let Some(q) = s.strip_prefix("/copy ").map(str::trim) {
                let q = q.to_lowercase();
                return [
                    ("code", "copy the last fenced code block"),
                    ("output", "copy the last tool output"),
                    ("all", "copy the conversation as text"),
                ]
                .iter()
                .filter(|(n, _)| n.starts_with(&q))
                .map(|(n, d)| entry(format!("/copy {n}"), d.to_string(), true))
                .collect();
            }
            if s.contains(char::is_whitespace) {
                return vec![];
            }
            // Names that start with the query, then names containing it, then descriptions.
            let q = s[1..].to_lowercase();
            let rank = |n: &str, d: &str| {
                let n = n.to_lowercase();
                if n.starts_with(&q) {
                    Some(0)
                } else if n.contains(&q) {
                    Some(1)
                } else {
                    (q.chars().count() > 1 && d.to_lowercase().contains(&q)).then_some(2)
                }
            };
            let mut hits: Vec<(u8, Entry)> = COMMANDS
                .iter()
                .filter_map(|&(n, d, arg)| Some((rank(n, d)?, entry(format!("/{n}{}", if arg { " " } else { "" }), d.to_string(), !arg))))
                .chain(crate::mods::session().commands.iter()
                    .filter_map(|(n, cmd)| Some((rank(n, &cmd.description)?, entry(format!("/{n}{}", if cmd.takes_args() { " " } else { "" }), cmd.description.clone(), !cmd.takes_args())))))
                .collect();
            hits.sort_by_key(|h| h.0);
            return hits.into_iter().map(|h| h.1).collect();
        }

        // `@file` fuzzy path autocomplete.
        if let Some((start, end, query)) = at_token(&self.input, self.cur) {
            if self.dismissed_at == Some(start) {
                return vec![];
            }
            if self.files.is_empty() && self.files_loading {
                return vec![placeholder("scanning workspace files…")];
            }
            let matches = fuzzy_rank_files(&self.files, &query, 30);
            return matches
                .into_iter()
                .map(|path| {
                    let rep = if path.contains(char::is_whitespace) {
                        format!("@\"{path}\" ")
                    } else {
                        format!("@{path} ")
                    };
                    let dir = path.rsplit_once('/').map_or("", |(d, _)| d);
                    Entry {
                        label: format!("@{path}"),
                        desc: dir.to_string(),
                        run: false,
                        replace: Some((start, end, rep)),
                        placeholder: false,
                    }
                })
                .collect();
        }

        vec![]
    }

    fn on_key(&mut self, k: KeyEvent) {
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        let alt = k.modifiers.contains(KeyModifiers::ALT);
        // With text selected, Ctrl+C copies it (instead of interrupting); any key clears it.
        let sel = self.select.take();
        if let Some(sel) = sel.filter(|_| ctrl && k.code == KeyCode::Char('c')) {
            let text = self.selected_text(sel);
            return self.copy(&text, "selection");
        }

        // 1. The way out goes before what else is asked, then the isolated approval modal.
        if self.leaving.is_some() {
            self.on_key_exit(k, ctrl);
            return;
        }
        if self.ask.is_some() {
            self.on_key_ask(k, ctrl);
            return;
        }

        // 2. Strictly isolated `reply` mode (passwords/secrets NEVER leak to history, LLM, or kill_buf).
        if self.reply.is_some() {
            self.on_key_reply(k, ctrl, alt);
            return;
        }

        if self.panel_key(k) {
            return;
        }

        // Clear double-Ctrl+C warning on any non-Ctrl+C key.
        if !(ctrl && !alt && matches!(k.code, KeyCode::Char('c'))) {
            self.ctrl_c_at = None;
        }
        // Clear double-Esc rewind window (and its hint toast) on any non-Esc key.
        if !matches!(k.code, KeyCode::Esc) {
            self.clear_rewind_hint();
        }

        self.prewarm();
        let quiet = matches!(self.voice, voice::Voice::Off);
        if !quiet && (k.code == KeyCode::Esc || ctrl && k.code == KeyCode::Char('c')) {
            return self.voice_cancel();
        }
        // Enter ends the recording; the words can be checked before they are sent.
        if matches!(self.voice, voice::Voice::Listening(_)) && k.code == KeyCode::Enter {
            return self.voice_key();
        }
        if self.mod_key(k) {
            return;
        }

        // 3. Popup menu navigation & completion.
        let menu = self.menu();
        if !menu.is_empty() {
            let actionable = menu.iter().any(|e| !e.placeholder);
            let sel = self.sel.min(menu.len() - 1);
            let e = menu[sel].clone();
            match k.code {
                KeyCode::Up if actionable => {
                    self.sel = sel.checked_sub(1).unwrap_or(menu.len() - 1);
                    return;
                }
                KeyCode::Down if actionable => {
                    self.sel = (sel + 1) % menu.len();
                    return;
                }
                KeyCode::Tab if actionable && !e.placeholder => {
                    self.apply_menu_entry(&e, false);
                    return;
                }
                KeyCode::Enter if actionable && !e.placeholder && !k.modifiers.intersects(KeyModifiers::SHIFT | KeyModifiers::ALT | KeyModifiers::CONTROL) => {
                    self.apply_menu_entry(&e, true);
                    return;
                }
                KeyCode::Esc => {
                    if let Some((start, _, _)) = at_token(&self.input, self.cur) {
                        self.dismissed_at = Some(start);
                    } else {
                        self.set_input("");
                    }
                    return;
                }
                _ => {}
            }
        }

        // A page keeps two rows of what was on screen.
        let page = self.view_map.rows.saturating_sub(2).max(1) as isize;
        match k.code {
            KeyCode::Char('c') if ctrl && !alt => {
                if self.running {
                    self.interrupt();
                } else if !self.input.is_empty() {
                    self.set_input("");
                } else if self.ctrl_c_at.is_some_and(|t| t.elapsed() < CTRL_C_WINDOW) {
                    self.exit();
                } else {
                    self.ctrl_c_at = Some(Instant::now());
                }
            }
            KeyCode::Char('d') if ctrl && !alt && self.input.is_empty() => self.exit(),
            KeyCode::Char('l') if ctrl && !alt => self.wipe = true,
            KeyCode::Char('g') if ctrl && !alt => self.enhance_key(),
            KeyCode::Char('t') if ctrl && !alt => self.voice_key(),
            KeyCode::Char('o') if ctrl && !alt => self.toggle_expand(),
            // Toggle expanded tool outputs: Ctrl+E when input is empty, or Alt+E anytime.
            KeyCode::Char('e') if (ctrl && !alt && self.input.is_empty()) || (alt && !ctrl) => {
                self.toggle_expand_tools();
            }
            // Keep running commands alive as background jobs; the turn goes on.
            KeyCode::Char('b') if ctrl && !alt && self.running => {
                self.detach.fetch_add(1, Relaxed);
            }
            KeyCode::Char('v') if ctrl && !alt => self.paste_image(),
            // Pop last queued message back into the editor for editing/cancellation.
            KeyCode::Char('x') if ctrl && !alt => {
                if let Some(popped) = self.queue.pop_back() {
                    if self.input.is_empty() {
                        self.set_input(&popped);
                    } else {
                        self.splice_input(&format!("\n{popped}"));
                    }
                }
            }
            KeyCode::Esc if self.running => self.interrupt(),
            KeyCode::Esc => {
                if self.scroll > 0 {
                    self.scroll_to(0);
                    self.clear_rewind_hint();
                } else if self.input.is_empty() && !self.checkpoints.is_empty() {
                    if self.esc_rewind_at.is_some_and(|t| t.elapsed() < ESC_REWIND_WINDOW) {
                        self.esc_rewind_at = None;
                        self.toast = None;
                        self.set_input("/undo ");
                    } else {
                        self.esc_rewind_at = Some(Instant::now());
                        self.show_toast("press Esc again to open /undo checkpoints", false);
                    }
                }
            }
            KeyCode::BackTab => {
                let prev = self.auto.fetch_xor(true, Relaxed);
                self.show_toast(
                    if !prev { "⏵⏵ auto-accept enabled" } else { "auto-accept disabled" },
                    false,
                );
            }
            KeyCode::PageUp => self.scroll_by(page),
            KeyCode::PageDown => self.scroll_by(-page),
            KeyCode::Enter if k.modifiers.intersects(KeyModifiers::SHIFT | KeyModifiers::ALT) => self.insert('\n'),
            KeyCode::Char('j') if ctrl && !alt => self.insert('\n'),
            // Send now / steer: Ctrl+Enter or Alt+S (non-Kitty terminal fallback).
            KeyCode::Enter if ctrl && !alt && !matches!(self.input.first(), Some('/' | '!')) => self.send_now(),
            KeyCode::Char('s') if alt && !ctrl && !matches!(self.input.first(), Some('/' | '!')) => self.send_now(),
            KeyCode::Enter => {
                let t = self.input.iter().collect::<String>().trim().to_string();
                if !t.is_empty() {
                    self.set_input("");
                    self.submit(t);
                }
            }
            // Line-scoped Emacs/readline shortcuts + kill/yank ring.
            KeyCode::Char('a') if ctrl && !alt => self.cur = self.line_start(),
            KeyCode::Char('e') if ctrl && !alt => self.cur = self.line_end(),
            KeyCode::Char('u') if ctrl && !alt => {
                let start = self.line_start();
                if self.cur > start {
                    self.kill_buf = self.input.drain(start..self.cur).collect();
                    self.cur = start;
                    self.reset_menu_sel();
                    self.on_input_changed();
                }
            }
            KeyCode::Char('k') if ctrl && !alt => {
                let end = self.line_end();
                if end > self.cur {
                    self.kill_buf = self.input.drain(self.cur..end).collect();
                    self.reset_menu_sel();
                    self.on_input_changed();
                } else if self.cur < self.input.len() && self.input[self.cur] == '\n' {
                    self.input.remove(self.cur);
                    self.kill_buf = "\n".into();
                    self.reset_menu_sel();
                    self.on_input_changed();
                }
            }
            KeyCode::Char('w') if ctrl && !alt => self.del_word_back(true),
            KeyCode::Backspace if ctrl || alt => self.del_word_back(true),
            KeyCode::Char('d') if alt && !ctrl => self.del_word_fwd(),
            KeyCode::Delete if ctrl => self.del_word_fwd(),
            KeyCode::Char('y') if ctrl && !alt => {
                if !self.kill_buf.is_empty() {
                    let y = self.kill_buf.clone();
                    self.splice_input(&y);
                }
            }
            KeyCode::Char('b') if alt && !ctrl => self.move_word_left(),
            KeyCode::Char('f') if alt && !ctrl => self.move_word_right(),
            KeyCode::Left if ctrl || alt => self.move_word_left(),
            KeyCode::Right if ctrl || alt => self.move_word_right(),
            // Plain char input (guard Alt+<char>; allow AltGr = Ctrl+Alt on Windows).
            KeyCode::Char(c) if (!ctrl && !alt) || (cfg!(windows) && ctrl && alt) => self.insert(c),
            KeyCode::Backspace if self.cur > 0 => {
                self.cur -= 1;
                self.input.remove(self.cur);
                self.reset_menu_sel();
                self.on_input_changed();
            }
            KeyCode::Delete if self.cur < self.input.len() => {
                self.input.remove(self.cur);
                self.reset_menu_sel();
                self.on_input_changed();
            }
            KeyCode::Char('d') if ctrl && !alt && self.cur < self.input.len() => {
                self.input.remove(self.cur);
                self.reset_menu_sel();
                self.on_input_changed();
            }
            KeyCode::Left => self.cur = self.cur.saturating_sub(1),
            KeyCode::Right => self.cur = (self.cur + 1).min(self.input.len()),
            KeyCode::Home if self.input.is_empty() => self.scroll_to(self.scroll_max),
            KeyCode::End if self.input.is_empty() => self.scroll_to(0),
            KeyCode::Home => self.cur = self.line_start(),
            KeyCode::End => self.cur = self.line_end(),
            KeyCode::Up => {
                if self.on_first_line() {
                    self.hist_move(-1);
                } else {
                    self.move_line_vert(-1);
                }
            }
            KeyCode::Down => {
                if self.on_last_line() {
                    self.hist_move(1);
                } else {
                    self.move_line_vert(1);
                }
            }
            _ => {}
        }
    }

    fn on_key_exit(&mut self, k: KeyEvent, ctrl: bool) {
        // With the jobs finished meanwhile there is nothing to stop: the middle answer is gone.
        let step = if (self.jobs)().is_empty() { 2 } else { 1 };
        let Some(exit) = &mut self.leaving else { return };
        let answer = match k.code {
            KeyCode::Up => {
                exit.sel = exit.sel.saturating_sub(step);
                return;
            }
            KeyCode::Down => {
                exit.sel = (exit.sel + step).min(2);
                return;
            }
            KeyCode::Enter if exit.shown_at.elapsed() >= ASK_ENTER_GUARD => exit.sel,
            KeyCode::Char('1' | 'k' | 'K') if !ctrl => 0,
            KeyCode::Char('2' | 's' | 'S') if !ctrl => 1,
            KeyCode::Char('3' | 'n' | 'N') | KeyCode::Esc if !ctrl => 2,
            KeyCode::Char('c') if ctrl => 2,
            _ => return,
        };
        self.leaving = None;
        if answer < 2 {
            (self.keep_jobs, self.quit) = (answer == 0, true);
        }
        // A question that came up meanwhile is seen only now: this key mustn't answer it too.
        let now = Instant::now();
        self.ask.iter_mut().for_each(|a| a.shown_at = now);
        self.reply.iter_mut().for_each(|r| r.shown_at = now);
    }

    fn on_key_ask(&mut self, k: KeyEvent, ctrl: bool) {
        let Some(ask) = &mut self.ask else { return };
        let dangerous = ask.req.danger.is_some();
        match k.code {
            KeyCode::Up => {
                if dangerous {
                    ask.sel = 0;
                } else {
                    ask.sel = ask.sel.saturating_sub(1);
                }
                return;
            }
            KeyCode::Down => {
                if dangerous {
                    ask.sel = 2;
                } else {
                    ask.sel = (ask.sel + 1).min(2);
                }
                return;
            }
            KeyCode::PageUp => {
                ask.scroll = ask.scroll.saturating_sub(8);
                return;
            }
            KeyCode::PageDown => {
                ask.scroll = ask.scroll.saturating_add(8);
                return;
            }
            _ => {}
        }
        // What was being typed when the question came up is no answer to it; denying always works.
        let guarded = ask.shown_at.elapsed() < ASK_ENTER_GUARD;
        let a = match k.code {
            KeyCode::Char('y') | KeyCode::Char('Y') if !ctrl && !guarded => 'y',
            KeyCode::Char('1') if !ctrl && !guarded && !dangerous => 'y',
            KeyCode::Char('2') if !ctrl && !guarded && !dangerous => 'a',
            KeyCode::Char('3') if !ctrl => 'n',
            KeyCode::Enter if !guarded && (!dangerous || ask.sel == 2) => match ask.sel {
                0 => 'y',
                1 => 'a',
                _ => 'n',
            },
            KeyCode::Char('a') | KeyCode::Char('A') | KeyCode::BackTab if !ctrl && !guarded && !dangerous => 'a',
            KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc if !ctrl => 'n',
            KeyCode::Char('c') if ctrl => 'n',
            _ => return,
        };
        if let Some(ask) = self.ask.take() {
            self.toast = None;
            let _ = ask.tx.send(a);
            if a == 'a' {
                self.auto.store(true, Relaxed);
            }
        }
        // A question behind it is seen only now.
        self.reply.iter_mut().for_each(|r| r.shown_at = Instant::now());
    }

    /// Takes back every open question, which lets the tools that ask go on, and restores the draft.
    fn drop_questions(&mut self) {
        self.reply_queue.clear();
        if self.reply.take().is_some() {
            (self.input, self.cur) = std::mem::take(&mut self.set_aside);
        }
    }

    fn finish_reply(&mut self, answer: Option<String>) {
        if let Some(rp) = self.reply.take() {
            self.toast = None;
            let _ = rp.tx.send(answer);
        }
        self.input.clear();
        self.cur = 0;
        if let Some(next) = self.reply_queue.pop_front() {
            // The click or key that answered this one can't answer the next as well.
            self.reply = Some(ReplyPrompt { shown_at: Instant::now(), ..next });
            self.status = "waiting for your input".into();
        } else {
            (self.input, self.cur) = std::mem::take(&mut self.set_aside);
            self.status = "running".into();
        }
    }

    fn on_key_reply(&mut self, k: KeyEvent, ctrl: bool, alt: bool) {
        let Some(rp) = &mut self.reply else { return };
        let plain = !ctrl && !alt || (cfg!(windows) && ctrl && alt);
        match k.code {
            KeyCode::Enter if !ctrl && !alt && !k.modifiers.contains(KeyModifiers::SHIFT) => {
                // What was being typed when the question came up is no answer to it.
                let early = rp.shown_at.elapsed() < ASK_ENTER_GUARD;
                if early || (rp.own() && self.input.is_empty() && !rp.q.options.is_empty()) {
                    return;
                }
                let text = rp.q.options.get(rp.sel).cloned().unwrap_or_else(|| self.input.iter().collect());
                self.finish_reply(Some(text));
            }
            KeyCode::Esc => self.finish_reply(None),
            KeyCode::Char('c') if ctrl => self.finish_reply(None),
            KeyCode::Up | KeyCode::Down => rp.step(k.code == KeyCode::Up),
            KeyCode::PageUp | KeyCode::PageDown => rp.scroll(k.code == KeyCode::PageUp, 4),
            KeyCode::Char(c) if !rp.own() && plain && !c.is_control() => {
                let digits = rp.digits.take().filter(|d| d.1.elapsed() < DIGIT_WINDOW);
                let text = digits.map_or(String::new(), |d| d.0) + &c.to_string();
                match text.parse::<usize>() {
                    Ok(n) if c.is_ascii_digit() && (1..=rp.q.options.len()).contains(&n) => {
                        rp.pick(n - 1);
                        rp.digits = Some((text, Instant::now()));
                    }
                    _ => self.type_reply(&text),
                }
            }
            _ if !rp.own() => {}
            KeyCode::Backspace if ctrl || alt => self.del_word_back(false),
            KeyCode::Backspace if self.cur > 0 => {
                self.cur -= 1;
                self.input.remove(self.cur);
            }
            KeyCode::Delete if self.cur < self.input.len() => {
                self.input.remove(self.cur);
            }
            KeyCode::Left => self.cur = self.cur.saturating_sub(1),
            KeyCode::Right => self.cur = (self.cur + 1).min(self.input.len()),
            KeyCode::Home => self.cur = 0,
            KeyCode::Char('a') if ctrl && !alt => self.cur = 0,
            KeyCode::End => self.cur = self.input.len(),
            KeyCode::Char('e') if ctrl && !alt => self.cur = self.input.len(),
            KeyCode::Char('u') if ctrl && !alt => {
                self.input.drain(..self.cur);
                self.cur = 0;
            }
            KeyCode::Char('w') if ctrl && !alt => self.del_word_back(false),
            KeyCode::Char(c) if plain && !c.is_control() => self.type_reply(&c.to_string()),
            _ => {}
        }
    }

    /// Writes into the user's own answer to a question.
    fn type_reply(&mut self, text: &str) {
        let Some(rp) = &mut self.reply else { return };
        rp.pick(rp.q.options.len());
        self.input.splice(self.cur..self.cur, text.chars());
        self.cur += text.chars().count();
    }

    fn apply_menu_entry(&mut self, e: &Entry, submit_if_run: bool) {
        if let Some((start, end, rep)) = &e.replace {
            let end = (*end).min(self.input.len());
            let start = (*start).min(end);
            let chars: Vec<char> = rep.chars().collect();
            let n = chars.len();
            self.input.splice(start..end, chars);
            self.cur = start + n;
            self.reset_menu_sel();
            return;
        }
        if submit_if_run && e.run {
            let label = e.label.clone();
            self.set_input("");
            self.submit(label);
        } else {
            self.set_input(&e.label);
        }
    }

    /// `/settings` opens the view, `/settings KEY` finds one, `/settings KEY VALUE` changes it.
    fn settings_cmd(&mut self, arg: &str) {
        let done = match arg.split_once(char::is_whitespace) {
            Some((key, text)) => self.change_setting(key, text),
            None => match config::read_config(&config::config_path()) {
                Ok(raw) => {
                    self.panel = Some(Panel::Settings { query: arg.into(), selected: 0, edit: None, raw, said: None });
                    return;
                }
                Err(e) => Err(e),
            },
        };
        self.note(done.unwrap_or_else(|e| format!("settings: {e}")));
    }

    /// Saves a setting and applies it; says what happened.
    fn change_setting(&mut self, key: &str, text: &str) -> Res<String> {
        let s = settings::find(key).ok_or_else(|| format!("no setting named {key}; /settings lists them"))?;
        let val = s.parse(text)?;
        if let ("theme", Some(t)) = (s.key, val.as_str())
            && !crate::mods::session().themes.contains_key(t)
        {
            return Err(format!("no theme named {t}; /theme lists them"));
        }
        settings::save(s.key, &val)?;
        let raw = serde_json::json!({ s.key: val });
        let shown = s.saved(&raw).unwrap_or_else(|| format!("default ({})", s.default));
        if let Some(by) = settings::overridden(s.key) {
            return Ok(format!("{key} saved as {shown}, but {by} wins in this session"));
        }
        if s.restart {
            return Ok(format!("{key} saved as {shown}; restart atom to apply it"));
        }
        match s.key {
            "reduced_motion" => {
                self.reduced_motion = settings::on(&raw, s.key);
                STILL.store(self.reduced_motion, Relaxed);
            }
            "expand_thinking" if self.expand != settings::on(&raw, s.key) => self.toggle_expand(),
            "expand_tools" if self.expand_tools != settings::on(&raw, s.key) => self.toggle_expand_tools(),
            "expand_thinking" | "expand_tools" => {}
            "theme" => self.theme = val.as_str().unwrap_or_default().into(),
            "discord" => self.share_on_discord(settings::on(&raw, s.key)),
            _ => {
                if let Some(c) = &mut self.cfg {
                    c.set(s.key, &val);
                    self.o.keepalive_min = c.keepalive_min;
                    if let Some(l) = self.live.as_mut().filter(|l| (l.auth, &l.base_url) == (c.auth, &c.base_url)) {
                        l.set(s.key, &val);
                    }
                }
                self.send(Cmd::Setting(s.key, val));
                if self.running {
                    return Ok(format!("{key} saved as {shown}; applies after this turn"));
                }
            }
        }
        Ok(format!("{key} set to {shown}"))
    }

    fn toggle_expand(&mut self) {
        self.expand = !self.expand;
        for it in self.items.iter_mut().filter(|i| matches!(i.kind, Kind::Think { .. })) {
            it.flipped = false;
            it.invalidate();
        }
        self.show_toast(
            if self.expand { "thinking blocks expanded" } else { "thinking blocks collapsed" },
            false,
        );
    }

    fn toggle_expand_tools(&mut self) {
        self.select = None;
        self.expand_tools = !self.expand_tools;
        for it in self.items.iter_mut().filter(|i| matches!(i.kind, Kind::Tool { .. } | Kind::Group { .. })) {
            it.flipped = false;
            it.invalidate();
        }
        self.show_toast(
            if self.expand_tools { "tool outputs & diffs expanded" } else { "tool outputs & diffs collapsed" },
            false,
        );
    }

    fn reset_menu_sel(&mut self) {
        self.sel = 0;
        self.menu_scroll = 0;
        self.dismissed_at = None;
    }

    fn check_at_trigger(&mut self) {
        if at_token(&self.input, self.cur).is_some() {
            self.ensure_files();
        }
    }

    fn insert(&mut self, c: char) {
        self.input.insert(self.cur, c);
        self.cur += 1;
        self.reset_menu_sel();
        self.on_input_changed();
    }

    /// Store a pasted block under a `[ pasted N lines ]` placeholder token.
    fn store_paste(&mut self, text: &str) -> String {
        let n = text.lines().count().max(1);
        let word = if n == 1 { "line" } else { "lines" };
        let mut tok = format!("[ pasted {n} {word} ]");
        let mut k = 2;
        while self.pastes.contains_key(&tok) {
            tok = format!("[ pasted {n} {word} #{k} ]");
            k += 1;
        }
        self.pastes.insert(tok.clone(), text.to_string());
        tok
    }

    /// Store a pasted image path under a `[ Image N ]` placeholder token.
    fn store_image(&mut self, path: String) -> String {
        let tok = format!("[ Image {} ]", self.next_image);
        self.next_image += 1;
        let formatted = if path.contains(char::is_whitespace) { format!("\"{path}\"") } else { path };
        self.images.insert(tok.clone(), formatted);
        tok
    }

    /// Insert a placeholder token at the cursor with spacing around it.
    fn insert_token(&mut self, tok: &str) {
        let lead = if self.cur > 0 && !matches!(self.input[self.cur - 1], ' ' | '\n') { " " } else { "" };
        self.splice_input(&format!("{lead}{tok} "));
    }

    /// Expand placeholder tokens back to their full pasted text or image path.
    fn expand_tokens(&self, s: &str) -> String {
        if self.pastes.is_empty() && self.images.is_empty() {
            return s.to_string();
        }
        let mut out = String::with_capacity(s.len());
        let mut i = 0;
        while let Some(rel) = s[i..].find('[') {
            let at = i + rel;
            out.push_str(&s[i..at]);
            let rest = &s[at..];
            let hit = self
                .pastes
                .iter()
                .chain(self.images.iter())
                .find(|(tok, _)| rest.starts_with(tok.as_str()));
            if let Some((tok, val)) = hit {
                out.push_str(val);
                i = at + tok.len();
            } else {
                out.push('[');
                i = at + 1;
            }
        }
        out.push_str(&s[i..]);
        out
    }

    /// Alert the user that the agent is blocked on them: in-app toast plus a
    /// terminal bell/OSC notification and a desktop notification when available.
    fn notify_user(&mut self, title: &str, body: &str) {
        self.show_toast(format!("🔔 {body}"), true);
        if !self.notify_terminal {
            return;
        }
        let clean: String = body.chars().map(|c| if c.is_control() { ' ' } else { c }).take(140).collect();
        use std::io::Write;
        let mut o = std::io::stdout();
        let _ = write!(o, "\x07\x1b]777;notify;{title};{clean}\x07\x1b]9;{title}: {clean}\x07");
        let _ = o.flush();
        #[cfg(not(windows))]
        {
            tools::start_aside(std::process::Command::new("notify-send").args(["-a", "atom", title, &clean]));
        }
    }

    fn splice_input(&mut self, s: &str) {
        let chars: Vec<char> = s.chars().collect();
        if chars.is_empty() {
            return;
        }
        let n = chars.len();
        self.input.splice(self.cur..self.cur, chars);
        self.cur += n;
        self.reset_menu_sel();
        self.on_input_changed();
    }

    fn on_input_changed(&mut self) {
        let s: String = self.input.iter().collect();
        if s.starts_with("/resume ") {
            self.ensure_sessions();
        }
        if s.starts_with("/model ") && self.models.is_empty() && !self.models_asked && !self.models_loading {
            self.models_asked = true;
            self.discover(true);
        }
        self.check_at_trigger();
        self.sync_menu_anim();
    }

    fn set_input(&mut self, s: &str) {
        self.input = s.chars().collect();
        self.cur = self.input.len();
        self.reset_menu_sel();
        self.on_input_changed();
        if s == "/resume " && self.sessions.is_empty() && !self.sessions_loading {
            self.note("no saved sessions in this directory yet");
        }
    }

    fn line_start(&self) -> usize {
        self.input[..self.cur].iter().rposition(|&c| c == '\n').map_or(0, |i| i + 1)
    }

    fn line_end(&self) -> usize {
        self.input[self.cur..].iter().position(|&c| c == '\n').map_or(self.input.len(), |i| self.cur + i)
    }

    fn on_first_line(&self) -> bool {
        !self.input[..self.cur].contains(&'\n')
    }

    fn on_last_line(&self) -> bool {
        !self.input[self.cur..].contains(&'\n')
    }

    fn move_line_vert(&mut self, dir: isize) {
        let cur_start = self.line_start();
        let target_col: usize = self.input[cur_start..self.cur].iter().map(|&c| cw(c)).sum();
        let (next_start, next_end) = if dir < 0 {
            if cur_start == 0 {
                return;
            }
            let prev_end = cur_start - 1;
            let prev_start = self.input[..prev_end].iter().rposition(|&c| c == '\n').map_or(0, |i| i + 1);
            (prev_start, prev_end)
        } else {
            let cur_end = self.line_end();
            if cur_end >= self.input.len() {
                return;
            }
            let ns = cur_end + 1;
            let ne = self.input[ns..].iter().position(|&c| c == '\n').map_or(self.input.len(), |i| ns + i);
            (ns, ne)
        };
        let mut col = 0usize;
        let mut pos = next_start;
        while pos < next_end {
            let w = cw(self.input[pos]);
            if col + w > target_col {
                break;
            }
            col += w;
            pos += 1;
        }
        self.cur = pos;
    }

    fn move_word_left(&mut self) {
        let mut i = self.cur;
        while i > 0 && self.input[i - 1].is_whitespace() {
            i -= 1;
        }
        if i > 0 && is_word_char(self.input[i - 1]) {
            while i > 0 && is_word_char(self.input[i - 1]) {
                i -= 1;
            }
        } else {
            while i > 0 && !self.input[i - 1].is_whitespace() && !is_word_char(self.input[i - 1]) {
                i -= 1;
            }
        }
        self.cur = i;
    }

    fn move_word_right(&mut self) {
        let n = self.input.len();
        let mut i = self.cur;
        while i < n && self.input[i].is_whitespace() {
            i += 1;
        }
        if i < n && is_word_char(self.input[i]) {
            while i < n && is_word_char(self.input[i]) {
                i += 1;
            }
        } else {
            while i < n && !self.input[i].is_whitespace() && !is_word_char(self.input[i]) {
                i += 1;
            }
        }
        self.cur = i;
    }

    fn del_word_back(&mut self, record_kill: bool) {
        let start = self.cur;
        self.move_word_left();
        if self.cur < start {
            let killed: String = self.input.drain(self.cur..start).collect();
            if record_kill {
                self.kill_buf = killed;
                self.reset_menu_sel();
                self.on_input_changed();
            }
        }
    }

    fn del_word_fwd(&mut self) {
        let start = self.cur;
        let n = self.input.len();
        let mut i = start;
        while i < n && self.input[i].is_whitespace() {
            i += 1;
        }
        if i < n && is_word_char(self.input[i]) {
            while i < n && is_word_char(self.input[i]) {
                i += 1;
            }
        } else {
            while i < n && !self.input[i].is_whitespace() && !is_word_char(self.input[i]) {
                i += 1;
            }
        }
        if i > start {
            self.kill_buf = self.input.drain(start..i).collect();
            self.reset_menu_sel();
            self.on_input_changed();
        }
    }

    fn hist_move(&mut self, d: isize) {
        if self.hist.is_empty() {
            return;
        }
        let i = (self.hidx as isize + d).clamp(0, self.hist.len() as isize) as usize;
        if i == self.hidx {
            return;
        }
        if self.hidx == self.hist.len() {
            self.draft = self.input.iter().collect();
        }
        self.hidx = i;
        let s = if i == self.hist.len() { self.draft.clone() } else { self.hist[i].clone() };
        self.set_input(&s);
    }

    fn remember(&mut self, t: &str) {
        if self.hist.last().is_none_or(|l| l != t) {
            let stored = self.expand_tokens(t);
            self.hist.push(t.to_string());
            let p = data_dir().join("history");
            if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(p) {
                let _ = writeln!(f, "{}", Value::from(stored.as_str()));
            }
        }
        self.hidx = self.hist.len();
    }

    fn submit(&mut self, t: String) {
        if !settings::has_secret(&t) {
            self.remember(&t);
        }
        self.scroll_to(0);
        if let Some(c) = t.strip_prefix('/') {
            return self.command(c);
        }
        // Accept the documented shell spelling when pasted directly into Atom.
        if let Some(c) = t.strip_prefix("atom ").filter(|c| {
            matches!(c.split(' ').next(), Some("plugins" | "mods")) && !c.contains('\n')
        }) {
            return self.command(c);
        }
        if let Some(c) = t.strip_prefix('!').map(str::trim).filter(|c| !c.is_empty()) {
            if self.running {
                return self.note("busy; press esc to interrupt first");
            }
            self.items.push(Item::new(Kind::User(t.clone())));
            self.begin("running");
            return self.send(Cmd::Shell(c.to_string()));
        }
        if self.running {
            self.queue.push_back(t);
        } else {
            self.start(t);
        }
    }

    /// ctrl+enter / alt+s: what you typed joins the queue and the whole queue goes
    /// now: into the running turn (a running command moves to the
    /// background, a generating model is interrupted), or at once when idle.
    fn send_now(&mut self) {
        let t = self.input.iter().collect::<String>().trim().to_string();
        if !t.is_empty() {
            self.set_input("");
            self.remember(&t);
            self.queue.push_back(t);
        }
        self.scroll_to(0);
        if self.queue.is_empty() {
            return;
        }
        let batch: Vec<String> = self.queue.drain(..).collect();
        if !self.running {
            return self.start(batch.join("\n\n"));
        }
        let expanded: Vec<String> = batch.into_iter().map(|s| self.expand_tokens(&s)).collect();
        self.steer.lock().unwrap().extend(expanded);
        self.interrupted = false;
        if self.items.iter().any(Item::live) {
            self.detach.fetch_add(1, Relaxed);
        } else {
            self.cancel.store(true, Relaxed);
            self.status = "steering".into();
        }
    }

    /// Messages waiting to go, shown just above the input.
    fn queued_rows(&self, w: usize) -> Vec<String> {
        let steer = self.steer.lock().map(|s| s.clone()).unwrap_or_default();
        let all: Vec<(&str, &String)> = steer
            .iter()
            .map(|t| ("sending", t))
            .chain(self.queue.iter().map(|t| ("queued", t)))
            .collect();
        let mut v: Vec<String> = all
            .iter()
            .take(4)
            .map(|(label, t)| {
                let first = sanitize_raw(t.lines().next().unwrap_or(""));
                let line = trunc(&first, w.saturating_sub(14));
                format!(" {ORCHID}↳{RST} {PLUM_MUTED}{label}:{RST} {LAVENDER}{line}{RST}")
            })
            .collect();
        if all.len() > 4 {
            v.push(format!(" {PLUM_MUTED}  +{} more{RST}", all.len() - 4));
        }
        if !self.queue.is_empty() {
            let hint = if self.running {
                format!(
                    "ctrl+enter / alt+s sends {} now · ctrl+x edits last",
                    if self.queue.len() == 1 { "it" } else { "them" }
                )
            } else {
                "ctrl+enter / alt+s sends · ctrl+x pops to editor".into()
            };
            v.push(format!(" {PLUM_FAINT}  {}{RST}", trunc(&hint, w.saturating_sub(4))));
        }
        v
    }

    fn start(&mut self, t: String) {
        crate::swarm::next_prompt(&t, crate::team::running() + crate::agent::bg_subagents_count() > 0);
        self.start_turn(t);
    }

    fn start_turn(&mut self, t: String) {
        self.fire("turn_start", "", &t);
        self.turn_chars = 0;
        self.interrupted = false;
        let prompt = self.expand_tokens(&t);
        self.items.push(Item::new(Kind::User(t)));
        self.begin("thinking");
        self.send(Cmd::Prompt(prompt));
    }

    /// `/goal TEXT` starts a goal, `/goal` shows it, `/goal clear` drops it.
    fn goal_cmd(&mut self, arg: &str) {
        match arg {
            "" => match &self.goal {
                Some((g, n)) => self.note(format!("goal ({n}/{GOAL_MAX_TURNS} follow-ups): {g}")),
                None => self.note("no goal set · /goal TEXT keeps the model working until it's really done"),
            },
            "clear" | "stop" | "off" => {
                let had = self.goal.take().is_some();
                self.note(if had { "goal cleared" } else { "no goal set" });
            }
            _ if self.running => self.note("busy; press esc to interrupt first"),
            g => {
                self.goal = Some((g.to_string(), 0));
                self.start(format!(
                    "Goal: {g}\n\nWork on this until it is completely done. You get more turns automatically, \
                     so take it step by step. Only when everything is done and checked, \
                     end your reply with a line `{GOAL_DONE}`. If you need a decision only I can make, \
                     call the `ask` tool with your question (or end with `{GOAL_BLOCKED} <what you need>` if you can't)."
                ));
            }
        }
    }

    /// After a turn under `/goal`: stop when the model says it's done or blocked,
    /// on interrupt, or at the turn cap; otherwise send the next follow-up.
    fn goal_step(&mut self, interrupted: bool) {
        let Some((g, n)) = self.goal.clone() else { return };
        let reply = self
            .items
            .iter()
            .rev()
            .take_while(|it| !matches!(it.kind, Kind::User(_)))
            .find_map(|it| match &it.kind {
                Kind::Text(t) if !t.trim().is_empty() => Some(t.clone()),
                _ => None,
            })
            .unwrap_or_default();
        let tail = |m: &str| reply.lines().rev().take(3).any(|l| l.trim().trim_matches('`').trim_start_matches("**").starts_with(m));
        // An API/run error would just repeat on every follow-up: stop instead.
        let errored = self.items.last().is_some_and(|it| matches!(it.kind, Kind::Error(_)));
        if interrupted || errored {
            self.goal = None;
            let why = if errored { "error" } else { "interrupted" };
            self.note(format!("goal stopped ({why}) · /goal {g} to restart"));
        } else if tail(GOAL_DONE) {
            self.goal = None;
            self.note(format!("goal complete after {} turn{}", n + 1, if n == 0 { "" } else { "s" }));
        } else if tail(GOAL_BLOCKED) {
            self.goal = None;
            self.note("goal paused: the model needs your input · reply, then /goal TEXT to resume");
        } else if n >= GOAL_MAX_TURNS {
            self.goal = None;
            self.note(format!("goal stopped after {GOAL_MAX_TURNS} follow-ups without finishing · /goal {g} to keep going"));
        } else {
            self.goal = Some((g.clone(), n + 1));
            self.note(format!("↻ goal · follow-up {}/{GOAL_MAX_TURNS}", n + 1));
            self.turn_chars = 0;
            self.begin("working on goal");
            self.send(Cmd::Prompt(format!(
                "[goal follow-up {}/{GOAL_MAX_TURNS}] Goal: {g}\n\nNot marked done yet. If something is still missing, do the next step now. \
                 If it is all done and checked, reply only with a short summary ending in `{GOAL_DONE}`. \
                 If you need my decision, call the `ask` tool with your question (or end with `{GOAL_BLOCKED} <what you need>` if you can't).",
                n + 1
            )));
        }
    }

    fn begin(&mut self, status: &str) {
        self.running = true;
        self.started = Instant::now();
        self.status = status.into();
    }

    fn interrupt(&mut self) {
        // Queued messages stay in the queue rather than firing blindly on Done.
        self.interrupted = true;
        self.cancel.store(true, Relaxed);
        self.drop_questions();
        self.status = "interrupting".into();
    }

    fn command(&mut self, c: &str) {
        let (name, arg) = c.split_once(' ').map_or((c, ""), |(a, b)| (a, b.trim()));
        match name {
            "selftest" => self.simulate([1, 10, 100, 1_000, 10_000, 100_000], Duration::from_secs(1)),
            "palette" => self.panel = Some(self.palette()),
            "settings" => self.settings_cmd(arg),
            "workspace" => {
                self.workspace = if self.workspace.is_some() && arg.is_empty() { None } else { Some(arg.to_string()) };
                if self.workspace.is_some() {
                    self.show_toast("Workspace · needs 84 columns · F4 close", false)
                }
            }
            "theme" => self.theme_cmd(arg),
            "timeline" => self.panel = Some(Panel::Timeline { selected: 0, confirm: false }),
            "status" => self.panel = Some(Panel::Session { top: 0 }),
            "tools" => self.panel = Some(self.tools_panel()),
            "voice" => self.voice_key(),
            "enhance" => {
                // The rewrite replaces what's in the composer, so the draft goes there first.
                self.set_input(arg);
                self.enhance(arg.to_string());
            }
            "help" | "?" => {
                for (n, d, _) in COMMANDS {
                    self.note(format!("/{n:<12} {d}"));
                }
                self.note(KEYS);
            }
            "exit" | "quit" | "q" => self.exit(),
            "agents" => {
                for l in crate::team::list().lines() {
                    self.note(l.to_string());
                }
            }
            "mcp" => {
                for l in crate::mcp::status() {
                    self.note(l);
                }
            }
            "mods" | "plugins" => self.mods_cmd(arg),
            "skills" => {
                let cwd = std::env::current_dir().unwrap_or_default();
                let text = if arg.trim() == "trust" { crate::skills::trust(&cwd).unwrap_or_else(|e| e) } else { crate::skills::listing(&cwd) };
                for l in text.lines() {
                    self.note(l.to_string());
                }
            }
            "cost" => self.show_cost(),
            "copy" => self.copy_last(arg),
            "jobs" if self.running => {
                let list = tools::jobs_list();
                for l in list.lines() {
                    self.note(l.to_string());
                }
            }
            "lsp" if self.running => {
                let cwd = std::env::current_dir().unwrap_or_default();
                for l in crate::lsp::status(&cwd).lines() {
                    self.note(l.to_string());
                }
            }
            "goal" => self.goal_cmd(arg),
            "swarm" => match arg {
                "" => {
                    self.note(crate::swarm::status());
                    for l in crate::team::list().lines() {
                        self.note(l.to_string());
                    }
                    self.note("/swarm TEXT starts one, /swarm 20 TEXT with at most 20 agents, /swarm stop ends it");
                }
                "on" | "off" => self.note("nothing to switch: the model always has its agent and task tools; /swarm TEXT starts a swarm"),
                "stop" => {
                    let n = crate::team::stop_all() + crate::agent::stop_bg_subagents();
                    self.note(if n == 0 { "no agents are at work".to_string() } else { format!("stopped {n} agent{}", if n == 1 { "" } else { "s" }) });
                }
                _ if self.running => self.note("busy; press esc to interrupt first"),
                text => match crate::swarm::begin(text) {
                    Ok((prompt, agents)) => {
                        agents.into_iter().for_each(|n| self.note(n));
                        if !self.auto.load(Relaxed) {
                            self.note("auto-accept is off: the agents can only read, not change anything · shift+tab turns it on");
                        }
                        self.start_turn(prompt);
                    }
                    Err(e) => self.note(e),
                },
            },
            _ if self.running => self.note("busy; press esc to interrupt first"),
            "context"|"pin"|"unpin"|"drop"|"route"|"remember"|"forget"=>self.send(Cmd::Configure(name.into(),arg.into())),
            "clear" | "new" => self.send(Cmd::Clear),
            "compact" => {
                self.begin("compacting");
                self.send(Cmd::Compact);
            }
            "prune" => self.send(Cmd::Prune),
            "slim" => {
                if arg.is_empty() {
                    self.send(Cmd::ContextMode(None));
                } else {
                    let low = arg.to_ascii_lowercase();
                    match low.as_str() {
                        "auto" | "on" | "slim" | "off" | "cache" => {
                            self.send(Cmd::ContextMode(Some(low)));
                        }
                        _ => self.note("usage: /slim [auto|on|off]"),
                    }
                }
            }
            "fork" => self.send(Cmd::Fork),
            "undo" | "rewind" => {
                if arg.is_empty() {
                    self.send(Cmd::Undo(None));
                } else if let Ok(id) = arg.parse::<usize>() {
                    self.send(Cmd::Undo(Some(id)));
                } else {
                    self.note("usage: /undo [checkpoint-id]");
                }
            }
            "checkpoints" => self.send(Cmd::Checkpoints),
            "export" => {
                let p = (!arg.is_empty()).then(|| arg.to_string());
                self.send(Cmd::Export(p));
            }
            "diff" => self.send(Cmd::Diff),
            "review" => {
                self.turn_chars = 0;
                self.interrupted = false;
                self.begin("reviewing diff");
                self.send(Cmd::Review);
            }
            "map" => {
                let q = (!arg.is_empty()).then(|| arg.to_string());
                self.send(Cmd::RepoMap(q));
            }
            "lsp" => self.send(Cmd::LspStatus),
            "memory" => self.send(Cmd::Memory),
            "jobs" => self.send(Cmd::Jobs),
            "search" => {
                if arg.is_empty() {
                    self.note("usage: /search <query>");
                } else {
                    self.send(Cmd::SearchSessions(arg.to_string()));
                }
            }
            "model" if arg.is_empty() => self.note(format!("model: {} · type /model and a space to pick", self.o.model)),
            "model" => self.send(Cmd::Model(arg.into())),
            "lottery" => match lottery::Lottery::new(&self.models, &self.o.model, self.reduced_motion) {
                Some(l) => self.panel = Some(Panel::Lottery(l)),
                None if self.models_loading => self.note("still listing models; try /lottery again in a moment"),
                None => self.note("no other models to draw from; add a provider with /login"),
            },
            "effort" => match arg {
                "low" | "medium" | "high" | "xhigh" | "max" => {
                    self.o.effort = Some(arg.into());
                    self.send(Cmd::Effort(self.o.effort.clone()));
                }
                "default" | "" => {
                    self.o.effort = None;
                    self.send(Cmd::Effort(None));
                }
                _ => self.note("effort: low, medium, high, xhigh, max, or default"),
            },
            "fast" => {
                self.o.fast = !self.o.fast;
                self.send(Cmd::Fast(self.o.fast));
                self.note(if self.o.fast {
                    "fast mode on (premium price; cache restarts)"
                } else {
                    "fast mode off"
                });
            }
            "resume" if arg.is_empty() => self.set_input("/resume "),
            // Do NOT clear `self.items` until `Ev::Session` actually arrives!
            "resume" => self.send(Cmd::Resume(arg.into())),
            "login" => self.login(),
            "providers" => {
                let lines: Vec<String> = self
                    .providers
                    .iter()
                    .map(|p| {
                        let n = self.models.iter().filter(|(id, _)| providers::owner(id, &self.providers) == p.name).count();
                        format!("{} · {} · {n} models", p.name, p.source)
                    })
                    .collect();
                if lines.is_empty() {
                    self.note("no providers found yet");
                }
                for l in lines {
                    self.note(l);
                }
            }
            _ => {
                if !self.mod_command(name, arg) {
                    self.note(format!("unknown command /{name}; try /help"));
                }
            }
        }
    }

    fn show_cost(&mut self) {
        let s = self.stats;
        let pct = if s.limit > 0 { (s.ctx * 100 / s.limit).min(100) } else { 0 };
        let cost_str = if s.cost <= 0.00001 {
            "$0.00".into()
        } else if s.cost < 0.01 {
            format!("${:.4}", s.cost)
        } else {
            format!("${:.2}", s.cost)
        };
        self.note(format!(
            "model: {} · context: {}/{} ({pct}%) · estimated cost: {cost_str}",
            self.o.model,
            k(s.ctx),
            k(s.limit)
        ));
        let total_in = s.fresh + s.cache_write + s.cached;
        let saved_pct = if total_in > 0 { s.cached * 100 / total_in } else { 0 };
        let mut tok = format!(
            "tokens: fresh {} · cache write {} · cached {} ({}% last hit, {}% session cached) · out {}",
            k(s.fresh),
            k(s.cache_write),
            k(s.cached),
            s.hit,
            saved_pct,
            k(s.out)
        );
        if s.reasoning > 0 {
            tok += &format!(" · reasoning {}", k(s.reasoning));
        }
        self.note(tok);
        if s.saved_tokens > 0 {
            self.note(format!("pruned: ~{} tokens saved", k(s.saved_tokens)));
        }
    }

    fn copy_last(&mut self, arg: &str) {
        let reply = self.items.iter().rev().find_map(|it| match &it.kind {
            Kind::Text(t) if !t.trim().is_empty() => Some(t.as_str()),
            _ => None,
        });
        let (text, what) = match arg.to_lowercase().as_str() {
            "" | "reply" => match reply {
                Some(r) => (r.trim().to_string(), "reply"),
                None => return self.note("nothing to copy yet"),
            },
            "code" => match reply.and_then(extract_last_code_block) {
                Some(code) => (code, "code block"),
                None => return self.note("no fenced code block in the last reply"),
            },
            "output" => {
                let out = self.items.iter().rev().find_map(|it| match &it.kind {
                    Kind::Tool { wait: None, done: Some((_, out)), .. } => Some(out.clone()),
                    _ => None,
                });
                match out {
                    Some(o) => (o, "tool output"),
                    None => return self.note("no tool output yet"),
                }
            }
            "all" => {
                let parts: Vec<String> = self
                    .items
                    .iter()
                    .filter_map(|it| match &it.kind {
                        Kind::User(t) => Some(format!("> {}", t.trim().replace('\n', "\n> "))),
                        Kind::Text(t) if !t.trim().is_empty() => Some(t.trim().to_string()),
                        _ => None,
                    })
                    .collect();
                if parts.is_empty() {
                    return self.note("nothing to copy yet");
                }
                (parts.join("\n\n"), "conversation")
            }
            _ => return self.note("/copy copies the last reply · /copy code · /copy output · /copy all · or drag over text"),
        };
        self.copy(&text, what);
    }

    /// Put text on the clipboard and say what was copied.
    fn copy(&mut self, text: &str, what: &str) {
        // What wasn't shown mustn't end up in the shell this is pasted into.
        let text = &*sanitize_raw(text);
        if text.is_empty() {
            return;
        }
        copy_to_clipboard(text);
        self.show_toast(format!("copied {} chars ({what})", text.chars().count()), false);
    }

    /// The transcript point under the mouse, kept inside the transcript.
    fn point(&self, col: usize, row: usize) -> (usize, usize) {
        let v = self.view_map;
        let r = row.saturating_sub(v.top).min(v.rows.saturating_sub(1));
        (v.start + r, col.min(v.width.saturating_sub(1)))
    }

    /// The selected transcript text, as plain text without gutters or trailing spaces.
    fn selected_text(&self, sel: Select) -> String {
        let ((s, _), (e, _)) = sel.span();
        let lines = self.items.iter().flat_map(|it| it.lines.iter()).enumerate().skip(s).take(e + 1 - s);
        let text: Vec<String> = lines
            .map(|(n, l)| {
                let (from, to) = sel.columns(n);
                picked(l, from, to).into_iter().map(|p| p.1).collect::<String>().trim_end().to_string()
            })
            .collect();
        text.join("\n").trim_matches('\n').to_string()
    }

    /// Runs the cooked-mode login prompt on the main screen, then swaps the provider.
    fn login(&mut self) {
        self.pause_ack.store(false, Relaxed);
        self.paused.store(true, Relaxed);
        let deadline = Instant::now() + Duration::from_millis(500);
        while !self.pause_ack.load(Relaxed) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        leave();
        let r = config::login();
        let _ = enter();
        self.wipe = true;
        self.paused.store(false, Relaxed);
        match r.map(|_| config::load()) {
            Ok(Some(c)) => {
                self.o.model = c.model.clone();
                self.o.anthropic = matches!(c.auth, Auth::Claude | Auth::Anthropic);
                self.pending_model = false;
                self.cfg = Some(c.clone());
                self.send(Cmd::Config(c));
                self.discover(false);
                self.note("logged in");
            }
            Ok(None) => self.note("login saved, but the config could not be loaded"),
            Err(e) => self.items.push(Item::new(Kind::Error(e))),
        }
    }

    // ---- drawing ----

    fn draw(&mut self) {
        // Query terminal size ONCE per frame to avoid resize races.
        let (tw, th) = terminal::size().map_or((80, 24), |(w, h)| (w as usize, h as usize));
        let w = tw.max(20);
        let h = th.max(6);
        self.last_h = h;

        let (mut rows, (cx, cy)) = self.frame(w, h);
        if color_enabled() {
            let tints = self.tints();
            for r in &mut rows {
                *r = glow::tint(r, &tints);
            }
        } else {
            for r in &mut rows {
                *r = strip_ansi(r);
            }
        }
        static DEPTH: OnceLock<Option<glow::Depth>> = OnceLock::new();
        let var = |k: &str| std::env::var(k).ok();
        // A dumb terminal gets the plain rows.
        if let Some(depth) = *DEPTH.get_or_init(|| (var("TERM").as_deref() != Some("dumb")).then(|| glow::depth(var))) {
            self.shine(&mut rows, (cx, cy));
            if depth != glow::Depth::Full {
                for r in &mut rows {
                    *r = glow::fewer_colours(r, depth);
                }
            }
        }
        let picking = self.reply.as_ref().is_some_and(|rp| !rp.own());
        let cursor_vis = self.leaving.is_none() && self.ask.is_none() && self.panel.is_none() && !picking;
        let cur_state = (cx, cy, cursor_vis);
        if rows == self.prev && self.prev_cursor == Some(cur_state) && !self.wipe {
            return;
        }

        let mut o: Vec<u8> = Vec::with_capacity(16 << 10);
        let _ = queue!(o, BeginSynchronizedUpdate, cursor::Hide);
        if std::mem::take(&mut self.wipe) {
            self.prev.clear();
            let _ = queue!(o, Clear(ClearType::All));
        } else if self.prev.len() != rows.len() || self.prev_w != w {
            // Every row is written over the old one: a cleared screen would flash while resizing.
            self.prev.clear();
        }
        self.prev_w = w;
        for (i, r) in rows.iter().enumerate() {
            if self.prev.get(i) == Some(r) {
                continue;
            }
            glow::paint_row(&mut o, i as u16, self.prev.get(i).map(String::as_str), r, w);
        }
        if cursor_vis {
            let _ = queue!(o, cursor::MoveTo(cx, cy), cursor::Show);
        }
        let _ = queue!(o, EndSynchronizedUpdate);
        let mut out = std::io::stdout();
        let _ = out.write_all(&o);
        let _ = out.flush();
        self.prev = rows;
        self.prev_cursor = Some(cur_state);
    }

    /// The model's light, faded over from the last model's. It greys while another window has the keyboard.
    fn light_up(&mut self) {
        let own = self.theme_color("glow").unwrap_or_else(|| glow::model_glow(&self.o.model));
        let want = if self.focused { own } else { lerp_rgb(own, (124, 128, 142), 0.7) };
        let t = self.light.2.map_or(1.0, |t| t.elapsed().as_secs_f64() / glow::FADE.as_secs_f64());
        let now = lerp_rgb(self.light.0, self.light.1, ease_out_cubic(t));
        if want != self.light.1 {
            self.light = if self.reduced_motion { (want, want, None) } else { (now, want, Some(Instant::now())) };
            return glow::set_glow(self.light.0);
        }
        glow::set_glow(now);
    }

    fn frame(&mut self, w: usize, h: usize) -> (Vec<String>, (u16, u16)) {
        self.light_up();
        let (mut rows, caret) = if self.panel.is_some() && self.leaving.is_none() {
            self.view_map = ViewMap::default();
            self.view_rows.clear();
            (self.panel_rows(w, h), (0, 0))
        } else {
            self.chat_rows(w, h)
        };
        self.pointer.spots = pointer::lift(&mut rows);
        (rows, caret)
    }

    fn chat_rows(&mut self, w: usize, h: usize) -> (Vec<String>, (u16, u16)) {
        let show_rule = h >= 12;
        // In a short window a question needs the rows of everything around it.
        let bare = !show_rule && self.reply.is_some() && self.ask.is_none() && self.leaving.is_none();
        let todo = if h >= 8 && !bare { self.todo_bar(w) } else { None };
        let fixed_chrome = if bare { 0 } else { 3 + usize::from(show_rule) + usize::from(todo.is_some()) };
        let max_box_h = h.saturating_sub(fixed_chrome).max(3);
        let (mut boxed, cr, cc) = self.input_box(w, max_box_h);
        let body = h.saturating_sub(fixed_chrome + boxed.len());
        let left = if self.workspace.is_some() && w >= 84 { w * 3 / 5 } else { w };
        let menu = self.menu_rows(w, body);
        let above = body.saturating_sub(menu.len());
        let mut queued = self.queued_rows(w);
        queued.truncate(body.saturating_sub(1));
        self.view_map.top = usize::from(!bare) + usize::from(show_rule);
        // The welcome atom fits itself above an open menu; a transcript stays put behind it.
        let mut view = self.viewport(left, if self.items.is_empty() { above } else { body - queued.len() });
        if left < w {
            self.split_workspace(&mut view, left, w - left - 3);
        }
        view.extend(queued);
        if !menu.is_empty() {
            view.truncate(above);
            self.view_rows.truncate(above);
        }
        let mut rows = Vec::with_capacity(h);
        if !bare {
            rows.push(self.header(w));
        }
        if show_rule {
            let used = self.stats.ctx as f64 / self.stats.limit.max(1) as f64;
            let ripple = self.done_at.filter(|_| !self.reduced_motion).map(|t| t.elapsed().as_secs_f64() / glow::RIPPLE.as_secs_f64());
            rows.push(glow::context_rail(w, used, ripple.filter(|p| *p < 1.0)));
        }
        rows.extend(view);
        rows.extend(todo);
        if !bare {
            rows.push(self.status_row(w));
        }
        if menu.first().is_some_and(|r| r.contains('╭')) {
            boxed[0] = boxed[0].replacen('╭', "├", 1).replacen('╮', "┤", 1);
        }
        rows.extend(menu);
        let top = rows.len();
        if !self.asking() {
            self.composer.0 = top + 1;
            boxed.iter_mut().for_each(|r| *r = touch(Hit::Composer, r));
        }
        rows.extend(boxed);
        if !bare {
            rows.push(self.footer(w));
        }
        rows.truncate(h);
        (rows, (cc.min(w - 1) as u16, (top + cr).min(h - 1) as u16))
    }

    fn header(&self, w: usize) -> String {
        let s = &self.stats;
        let brand = format!("  {ACCENT}{}{RST} {BOLD}{}", mods::mark(), gradient_text(&mods::brand(), 0.08, 0.36));
        let brand_w = vis(&brand);

        // Right-side telemetry segments (prioritized: verified, active LSP, ctx gauge, cache, cost).
        let mut right_parts: Vec<String> = Vec::new();
        match self.evidence.verified_state() {
            Some(true) => right_parts.push(format!("{GREEN}✓ verified{RST}")),
            Some(false) => right_parts.push(format!("{YELLOW}● unverified{RST}")),
            None => {}
        }
        if let Some(badge) = lsp_badge(&crate::lsp::active_servers(), w) {
            right_parts.push(badge);
        }
        if self.o.slim {
            right_parts.push(format!("{ORCHID}slim{RST}"));
        }
        if s.limit > 0 {
            let pct = (s.ctx as f64 / s.limit as f64).clamp(0.0, 1.0);
            let gcol = if pct >= 0.80 {
                RED
            } else if pct >= 0.60 {
                YELLOW
            } else {
                PLUM_MUTED
            };
            right_parts.push(format!("{gcol}{}/{}{RST}", k(s.ctx), k(s.limit)));
        }
        if s.hit > 0 || s.cached > 0 {
            let ccol = if s.hit >= 70 { GREEN } else { PLUM_MUTED };
            right_parts.push(format!("{ccol}cache {}%{RST}", s.hit));
        }
        if s.cost > 0.0001 {
            let c = if s.cost < 0.01 { format!("${:.3}", s.cost) } else { format!("${:.2}", s.cost) };
            right_parts.push(format!("{LAVENDER}{c}{RST}"));
        }
        right_parts.extend(self.mod_header().iter().map(|t| format!("{CYAN}{t}{RST}")));

        // Protect minimum left space for the brand and folder.
        let min_left = (brand_w + 2 + vis(&self.cwd).min(14)).min(w);
        let right_budget = w.saturating_sub(min_left + 2);
        let mut right = String::new();
        for part in &right_parts {
            let sep = if right.is_empty() { "" } else { " · " };
            if vis(&right) + vis(sep) + vis(part) + 2 <= right_budget {
                if !sep.is_empty() {
                    right.push_str(&format!("{PLUM_FAINT}{sep}{RST}"));
                }
                right.push_str(part);
            }
        }
        if !right.is_empty() {
            right = format!("{}  ", touch(SESSION, &right));
        }
        let right_w = vis(&right);

        // Left middle: cwd + git branch (the composer names the model).
        let mid_budget = w.saturating_sub(brand_w + right_w + 1);
        let mut mid = String::new();
        let mut used = 0usize;
        let branch_str = self
            .git_branch
            .as_deref()
            .filter(|b| !b.is_empty())
            .map(|b| format!(" ({})", sanitize_raw(b)));
        let branch_w = branch_str.as_ref().map_or(0, |b| vis(b));
        let rem_for_cwd = mid_budget.saturating_sub(used + 2 + branch_w);
        if rem_for_cwd >= 4 {
            let cwd_disp = trunc(&self.cwd, rem_for_cwd);
            used += 2 + vis(&cwd_disp);
            mid.push_str(&format!("  {PLUM_MUTED}{cwd_disp}{RST}"));
            if let Some(b) = &branch_str {
                if used + vis(b) <= mid_budget {
                    used += vis(b);
                    mid.push_str(&format!("{CYAN}{b}{RST}"));
                }
            }
        } else if let Some(b) = &branch_str {
            let avail = mid_budget.saturating_sub(used);
            if avail >= 5 {
                let b_disp = trunc(b, avail);
                used += vis(&b_disp);
                mid.push_str(&format!("{CYAN}{b_disp}{RST}"));
            }
        }

        let pad = w.saturating_sub(brand_w + used + right_w);
        let out = format!("{brand}{mid}{}{right}", " ".repeat(pad));
        if vis(&out) > w { trunc_styled(&out, w) } else { out }
    }

    fn todo_bar(&self, w: usize) -> Option<String> {
        let unfinished = self.todos.iter().any(|(_, st)| st != "done");
        if !unfinished {
            return None;
        }
        let total = self.todos.len().max(1);
        let done = self.todos.iter().filter(|(_, st)| st == "done").count();
        let current = self
            .todos
            .iter()
            .find(|(_, st)| st == "doing" || st == "in_progress")
            .or_else(|| self.todos.iter().find(|(_, st)| st != "done"))
            .map(|(t, _)| sanitize_raw(t))
            .unwrap_or_default();

        // Sleek violet-to-mint progress bar `━━━╸──`
        let bar_w = 6usize;
        let pct = (done as f64 / total as f64).clamp(0.0, 1.0);
        let filled = ((pct * bar_w as f64).floor() as usize).min(bar_w);
        let mut bar = String::new();
        for i in 0..bar_w {
            if i < filled {
                let rgb = lerp_rgb(dim(0.4), hot(0.2), i as f64 / (bar_w.saturating_sub(1).max(1) as f64));
                bar.push_str(&format!("{}━", fg_rgb(rgb)));
            } else if i == filled && done < total {
                bar.push_str(&format!("{ORCHID}╸"));
            } else {
                bar.push_str(&format!("{PLUM_FAINT}─"));
            }
        }
        bar.push_str(RST);

        let prefix = format!("  {bar} {PLUM_MUTED}{done}/{total}{RST}  {ACCENT}▸{RST} ");
        if vis(&prefix) >= w {
            return Some(trunc(&format!("  {done}/{total} ▸ {current}"), w));
        }
        let task = trunc(&current, w.saturating_sub(vis(&prefix) + 2));
        Some(touch(SESSION, &format!("{prefix}{LAVENDER}{task}{RST}")))
    }

    fn bg_badge(&self) -> String {
        let mut parts = Vec::new();
        let agents = crate::team::running();
        if agents > 0 {
            parts.push(format!("{agents} agent{}", if agents == 1 { "" } else { "s" }));
        }
        let jobs = tools::jobs_running_count();
        if jobs > 0 {
            parts.push(format!("{jobs} job{}", if jobs == 1 { "" } else { "s" }));
        }
        let bg_tasks = crate::agent::bg_subagents_count();
        if bg_tasks > 0 {
            parts.push(format!("{bg_tasks} bg task{}", if bg_tasks == 1 { "" } else { "s" }));
        }
        if parts.is_empty() {
            String::new()
        } else {
            format!(" · {}", parts.join(" · "))
        }
    }

    /// A short message over the status: the window's new size or a toast; true marks a warning.
    fn flash(&self, w: usize) -> Option<(String, bool)> {
        if self.resized.is_some_and(|t| t.elapsed() < RESIZE_NOTE) {
            return Some((format!("{w} × {}", self.last_h), false));
        }
        let (msg, at, warn) = self.toast.as_ref()?;
        (at.elapsed() < TOAST_DURATION).then(|| (msg.clone(), *warn))
    }

    /// What is going on, and at the right the way back to the newest output while scrolled away from it.
    fn status_row(&self, w: usize) -> String {
        if self.scroll == 0 {
            return self.status_text(w, w);
        }
        let keys = if w < 48 { "" } else { " · PgDn" };
        let below = format!(" ↓ {} line{}{keys} ", self.scroll, if self.scroll == 1 { "" } else { "s" });
        let row = self.status_text(w.saturating_sub(vis(&below) + 3), w);
        let pad = " ".repeat(w.saturating_sub(vis(&row) + vis(&below) + 2));
        trunc_styled(&format!("{row}{pad}{}", touch(Hit::Bottom, &format!("{BG_CARD_HDR}{ACCENT}{below}{RST}"))), w)
    }

    fn status_text(&self, w: usize, full: usize) -> String {
        // A mark in column 2 and the words after it, like the transcript's entries.
        let marked = |mark: &str, col: &str, words: &str| trunc_styled(&format!("  {mark}{RST} {col}{}{RST}", trunc(words, w.saturating_sub(5))), w);
        // 1. Double-Ctrl+C quit warning takes highest priority.
        if self.ctrl_c_at.is_some_and(|t| t.elapsed() < CTRL_C_WINDOW) {
            let bg_count = crate::team::running() + crate::agent::bg_subagents_count() + tools::jobs_running_count();
            let msg = if bg_count > 0 {
                format!("press Ctrl+C again to exit ({bg_count} background task{} running)", if bg_count == 1 { "" } else { "s" })
            } else {
                "press Ctrl+C again to exit".into()
            };
            return marked(&format!("{YELLOW}⚠"), YELLOW, &msg);
        }

        let bg = self.bg_badge();
        let flash = self.flash(full);
        if !self.running {
            // 2. Auto-dismissing micro-toast confirmation.
            if let Some((msg, warn)) = flash {
                return if warn { marked(&format!("{YELLOW}◆"), YELLOW, &msg) } else { marked(&format!("{ACCENT}✦"), LAVENDER, &msg) };
            }
            if let Some(ts) = &self.transient_status {
                let ms = self.started.elapsed().as_millis();
                let line = trunc(&format!("{ts}{bg}"), w.saturating_sub(5));
                return format!("{} {}", mini_atom(ms), shimmer_text(&line, ms, dim(0.15), glow::WHITE));
            }
            let mut parts = vec![];
            if !self.queue.is_empty() {
                parts.push(format!("{} queued", self.queue.len()));
            }
            if !bg.is_empty() {
                parts.push(bg.trim_start_matches(" · ").to_string());
            }
            return if parts.is_empty() { String::new() } else { marked(&format!("{PLUM_FAINT}·"), PLUM_MUTED, &parts.join(" · ")) };
        }

        // 3. Running: a small atom and a light sweeping over what's going on.
        let el = self.started.elapsed();
        let ms = el.as_millis();
        let running: Vec<&Kind> =
            self.items.iter().map(|i| &i.kind).filter(|k| matches!(k, Kind::Tool { done: None, wait: None, .. })).collect();
        let st = if let Some(ts) = &self.transient_status {
            ts.clone()
        } else if running.len() > 1 {
            format!("{} tools running", running.len())
        } else if let [Kind::Tool { name, input, .. }] = running[..] {
            format!("{name} {}", sanitize_raw(&tools::summary(name, input)))
        } else if self.status == "thinking" {
            // A timer cannot tell us what the model is doing.
            mods::thinking()
        } else {
            self.status.clone()
        };
        let bash = running.iter().any(|k| matches!(k, Kind::Tool { name, .. } if name == "bash"));
        let (steering, keys) = match (self.steer.lock().map_or(0, |s| s.len()), bash) {
            (0, true) => ("", "ctrl+b background · esc stop"),
            (0, false) => ("", "esc interrupt"),
            _ => (" · steering next step", "esc stop"),
        };
        // An open question takes the keys.
        let keys = if self.asking() { String::new() } else { format!(" · {RST}{}", hints(keys, " · ", LAVENDER, PLUM_MUTED)) };
        let toks = match self.turn_chars / 4 {
            0 => String::new(),
            n => format!(" · ~{} tok", k(n as u64)),
        };
        let time = match el.as_secs() {
            s if s < 60 => format!("{s}s"),
            s => format!("{}m {:02}s", s / 60, s % 60),
        };
        // The time and the way out stay; what else there is goes when it's tight.
        let long = format!("{PLUM_MUTED}{time}{toks}{bg}{steering}{keys}{RST}");
        let suffix = if vis(&long) + 24 <= w { long } else { format!("{PLUM_MUTED}{time}{steering}{keys}{RST}") };
        let budget = w.saturating_sub(8 + vis(&suffix));
        let row = match &flash {
            _ if self.ask.is_some() || self.reply.is_some() => format!("  {YELLOW}◐ {}{RST}", trunc(&st, budget)),
            Some((msg, warn)) => format!("{} {}{}{RST}", mini_atom(ms), if *warn { YELLOW } else { LAVENDER }, trunc(msg, budget)),
            None => format!("{} {}", mini_atom(ms), shimmer_text(&format!("{}…", trunc(&sanitize_raw(&st), budget)), ms, dim(0.15), glow::WHITE)),
        };
        trunc_styled(&format!("{row}  {suffix}"), w)
    }

    fn footer(&self, w: usize) -> String {
        let quiet = |text: &str| hints(text, " · ", PLUM_MUTED, PLUM_FAINT);
        let auto = if self.auto.load(Relaxed) {
            let lit = format!("{ORCHID}{BOLD}");
            hints("⏵⏵ auto-accept on", " · ", &lit, &lit)
        } else {
            quiet("shift+tab auto-accept")
        };
        let mut rest = String::new();
        if self.enhancing.is_some() {
            rest = format!("{PLUM_FAINT} · {ORCHID}✦ enhancing your prompt…{RST}{PLUM_FAINT} · {RST}{}", quiet("ctrl+g cancel"));
        } else if let Some((now, keys)) = self.voice_hint() {
            rest = format!("{PLUM_FAINT} · {RST}{now}{PLUM_FAINT} · {RST}{}", quiet(keys));
        } else if let Some(own) = self.mod_footer() {
            rest = format!("{PLUM_FAINT} · {RST}{}", quiet(&own));
        } else {
            let expand = if self.expand_tools { "ctrl+e collapse" } else { "ctrl+e expand" };
            let think = if self.expand { "ctrl+o hide thinking" } else { "ctrl+o thinking" };
            for hint in ["ctrl+p commands", "F2 status", "ctrl+r history", expand, think, "/undo", "@file"] {
                if vis(&auto) + vis(&rest) + 3 + vis(hint) + 4 <= w {
                    rest += &format!("{PLUM_FAINT} · {RST}{}", quiet(hint));
                }
            }
        }
        trunc_styled(&format!("  {auto}{rest}"), w)
    }

    /// What the open menu is filtered by, for highlighting it in the rows.
    fn menu_query(&self) -> String {
        if self.input.first() == Some(&'/') {
            let s: String = self.input[1..].iter().collect();
            return s.split_once(' ').map_or(s.as_str(), |(_, q)| q.trim()).to_ascii_lowercase();
        }
        at_token(&self.input, self.cur).map_or(String::new(), |(_, _, q)| q.to_ascii_lowercase())
    }

    /// The popup above the composer, framed so that the composer's top edge closes it.
    fn menu_rows(&mut self, w: usize, max_h: usize) -> Vec<String> {
        self.sync_menu_anim();
        let m = self.menu();
        if m.is_empty() || max_h == 0 {
            self.menu_scroll = 0;
            self.menu_open_at = None;
            self.menu_trail = (0, 0, None);
            return vec![];
        }
        let sel = self.sel.min(m.len() - 1);
        let framed = max_h >= 4 && w >= 18;
        let most = if max_h < 20 { 8 } else { 10 };
        let target = most.min(max_h - usize::from(framed)).min(m.len());

        // Slides open with an ease-out.
        let opening = self.menu_open_at.map(|t| t.elapsed().as_secs_f64() / MENU_SLIDE_DURATION.as_secs_f64());
        let shown = match opening.filter(|p| *p < 1.0 && target > 1) {
            Some(p) => ((ease_out_cubic(p) * target as f64).ceil() as usize).clamp(1, target),
            None => {
                self.menu_open_at = None;
                target
            }
        };
        // The list moves only when the selection would leave it.
        self.menu_scroll = self.menu_scroll.clamp((sel + 1).saturating_sub(shown), sel).min(m.len() - shown);
        let first = self.menu_scroll;

        // The row the selection left fades behind it.
        let (last, len, trail) = self.menu_trail;
        let moved = last != sel && len == m.len() && !self.reduced_motion;
        let trail = if moved { Some((last, Instant::now())) } else { trail.filter(|t| len == m.len() && t.1.elapsed() < MENU_TRAIL) };
        self.menu_trail = (sel, m.len(), trail);

        let kind = self.menu_kind;
        // Pickers drop the command from their rows: `/model ` is already in the composer.
        let name = |e: &Entry| {
            let l = e.label.trim_end();
            let bare = if matches!(kind, 2..=6 | 8) && !e.placeholder { l.split_once(' ').map_or(l, |(_, r)| r) } else { l };
            bare.to_string()
        };
        let cap = if kind == 7 { w.saturating_sub(8) } else { (w / 2).min(40) }.max(8);
        let lw = m.iter().map(|e| vis(&name(e))).max().unwrap_or(0).min(cap);
        let query = self.menu_query();
        let inner = if framed { w - 2 } else { w };
        let mut rows = Vec::with_capacity(shown + 1);
        if framed {
            let title = match kind {
                2 => "models",
                3 => "sessions",
                4 => "checkpoints",
                5 => "effort",
                6 => "copy",
                7 => "@files",
                8 => "context mode",
                _ => "commands",
            };
            let count = if m[0].placeholder { String::new() } else { format!("{}/{}", sel + 1, m.len()) };
            rows.push(glow::frame_top(w, &format!("{ACCENT}{BOLD}{title}"), &count));
        }
        for (i, e) in m.iter().enumerate().skip(first).take(shown) {
            let label = name(e);
            let row = if e.placeholder {
                format!("   {PLUM_MUTED}{label}{RST}")
            } else {
                let tone = if kind == 2 { fg_rgb(glow::model_glow(&label)) } else { LAVENDER.to_string() };
                // Unfiltered commands name their group where it starts.
                let group = |e: &Entry| command_group(e.label.trim_end().trim_start_matches('/'));
                let starts = kind == 1 && query.is_empty() && (i == first || group(&m[i - 1]) != group(e));
                let tag = if starts { group(e) } else { "" };
                glow::pick_row(&label, &sanitize_raw(&e.desc), tag, lw, inner, i == sel, &query, &tone)
            };
            let bg = match trail {
                _ if i == sel && !e.placeholder => BG_SELECT.to_string(),
                Some((from, at)) if from == i => glow::trail(at.elapsed().as_secs_f64() / MENU_TRAIL.as_secs_f64()),
                _ => String::new(),
            };
            let row = glow::bar(&bg, &row, inner);
            let row = if e.placeholder { row } else { touch(Hit::Menu(i), &row) };
            rows.push(if framed { glow::frame_row(&row, w, glow::thumb(i - first, shown, first, m.len())) } else { row });
        }
        rows
    }

    /// The bordered input box (or permission/reply modal) plus the caret's (row, col).
    fn input_box(&mut self, w: usize, max_h: usize) -> (Vec<String>, usize, usize) {
        let inner = w.saturating_sub(4).max(4);
        let is_normal = !self.asking();
        let border = if self.leaving.is_some() {
            YELLOW
        } else if let Some(ask) = &self.ask {
            if ask.req.danger.is_some() { RED } else { YELLOW }
        } else if self.reply.is_some() {
            YELLOW
        } else if self.running || !self.input.is_empty() {
            VIOLET
        } else {
            PLUM_MUTED
        };
        let row = |styled: String, width: usize| {
            let (styled, width) = if width > inner {
                let s = trunc_styled(&styled, inner);
                let vw = vis(&s);
                (s, vw)
            } else {
                (styled, width)
            };
            format!("{border}│{RST} {styled}{} {border}│{RST}", " ".repeat(inner.saturating_sub(width)))
        };
        let mut rows: Vec<String> = vec![];
        let mut question = String::new();
        let caret;
        // The microphone sits at the end of the draft's last row, if there's room for both.
        let (mic, mic_w) = if inner >= 30 { (self.mic(), voice::MIC_W) } else { (String::new(), 0) };
        let with_mic = |line: String, width: usize| format!("{line}{}{mic}", " ".repeat((inner - mic_w).saturating_sub(width)));

        if let Some(exit) = &mut self.leaving {
            let jobs = (self.jobs)();
            let n = jobs.len();
            let head = match n {
                0 => "the background jobs have finished".into(),
                1 => "1 background job is still running".into(),
                _ => format!("{n} background jobs are still running"),
            };
            rows.push(row(format!("{BOLD}{LAVENDER}{head}{RST}"), vis(&head)));
            let cancel = (2, "3. Cancel, stay in the session  (n / esc)");
            let choices = match n {
                0 => vec![(0, "1. Exit"), cancel],
                1 => vec![(0, "1. Keep it running and exit  (k)"), (1, "2. Stop it and exit  (s)"), cancel],
                _ => vec![(0, "1. Keep them running and exit  (k)"), (1, "2. Stop them and exit  (s)"), cancel],
            };
            if n == 0 && exit.sel == 1 {
                exit.sel = 0;
            }
            if max_h >= choices.len() + 3 {
                let mut room = max_h - choices.len() - 3;
                let agents = crate::team::running() + crate::agent::bg_subagents_count();
                let agents = match agents {
                    0 => None,
                    1 => Some("1 agent at work stops either way".to_string()),
                    _ => Some(format!("{agents} agents at work stop either way")),
                };
                let agents = agents.filter(|_| room > 1);
                room = room.saturating_sub(agents.iter().len()).min(5);
                let shown = if n > room { room.saturating_sub(1) } else { n };
                let more = (shown < n && room > 0).then(|| format!("and {} more", n - shown));
                for (id, cmd) in &jobs[..shown] {
                    let cmd = sanitize_raw(cmd).split_whitespace().collect::<Vec<_>>().join(" ");
                    let cmd = trunc(&cmd, inner.saturating_sub(8 + id.to_string().len()));
                    let line = format!("  {LAVENDER}job {id}{RST}  {PLUM_MUTED}{cmd}{RST}");
                    rows.push(row(line.clone(), vis(&line)));
                }
                for note in more.iter().chain(&agents) {
                    rows.push(row(format!("  {PLUM_MUTED}{note}{RST}"), 2 + vis(note)));
                }
                for (idx, label) in choices {
                    rows.push(row(choice_row(idx, label, exit.sel == idx, false, inner), inner));
                }
            } else {
                let keys = trunc("(k)eep running · (s)top · (n)o/esc cancel", inner);
                rows.push(row(format!("{PLUM_MUTED}{keys}{RST}"), vis(&keys)));
            }
            caret = (1, 2);
        } else if let Some(ask) = &mut self.ask {
            let dangerous = ask.req.danger.is_some();
            if let Some(reason) = &ask.req.danger {
                let clean = reveal(reason);
                let pfx = "⚠ DANGER: ";
                let pfx_w = vis(pfx);
                let msg = trunc(&clean, inner.saturating_sub(pfx_w));
                rows.push(row(format!("{RED}{BOLD}⚠ DANGER:{RST} {RED}{msg}{RST}"), pfx_w + vis(&msg)));
            }
            let choice_count = if dangerous { 2 } else { 3 };
            let summary = reveal(&ask.req.summary);
            // Wrap the request under "allow" (≤6 rows) leaving room for the choices.
            let q_cap = max_h.saturating_sub(rows.len() + choice_count + 3).clamp(1, 6);
            let qs = wrap_capped(&summary, inner.saturating_sub(7), q_cap);
            for (i, q) in qs.iter().enumerate() {
                let lead = if i == 0 { format!("{BOLD}{LAVENDER}allow{RST}") } else { "     ".into() };
                let end = if i + 1 == qs.len() && !q.ends_with('…') { "?" } else { "" };
                rows.push(row(format!("{lead} {q}{end}"), 6 + vis(q) + end.len()));
            }
            // Whether everything there is to approve is in the question already, as with a short command.
            let asked = |text: &str| !text.contains('\n') && summary.ends_with(text) && !qs.last().is_some_and(|q| q.ends_with('…'));

            let use_selector = max_h >= rows.len() + choice_count + 2;

            if let Some(prev) = &ask.req.preview {
                let clean_prev = reveal(prev);
                let prev_owned: Vec<String> = clean_prev.lines().map(str::to_string).collect();
                if !prev_owned.is_empty() && !asked(clean_prev.trim_end()) {
                    let tail_rows = if use_selector { choice_count + 1 } else { 2 };
                    let chrome_used = rows.len() + 2 + tail_rows; // + borders, divider and choices/keys
                    let max_vis = 14usize.min(max_h.saturating_sub(chrome_used));
                    if max_vis > 0 {
                        let is_diff = prev_owned
                            .iter()
                            .any(|l| l.starts_with("@@ ") || l.starts_with('+') || l.starts_with('-'));
                        let rendered_prev: Vec<String> = if is_diff {
                            render_diff_card_lines(&prev_owned, inner, prev_owned.len(), true).0
                        } else {
                            prev_owned
                                .iter()
                                .flat_map(|l| wrap(l, inner))
                                .map(|r| format!("{PLUM_MUTED}{r}"))
                                .collect()
                        };
                        let max_scroll = rendered_prev.len().saturating_sub(max_vis);
                        ask.scroll = ask.scroll.min(max_scroll);
                        let end = (ask.scroll + max_vis).min(rendered_prev.len());
                        let part = if rendered_prev.len() > max_vis {
                            format!(" {}-{} of {} · PgUp/PgDn ", ask.scroll + 1, end, rendered_prev.len())
                        } else {
                            String::new()
                        };
                        let rule = "─".repeat(inner.saturating_sub(10 + vis(&part)));
                        let div_txt = trunc(&format!("─ preview {rule}{part}"), inner);
                        rows.push(row(format!("{PLUM_FAINT}{div_txt}{RST}"), vis(&div_txt)));
                        for styled in &rendered_prev[ask.scroll..end] {
                            let sw = vis(styled);
                            rows.push(row(format!("{styled}{RST}"), sw));
                        }
                    }
                }
            }

            if use_selector {
                let choices: Vec<(usize, &str, bool)> = if dangerous {
                    vec![
                        (0, "· Yes, approve dangerous  (press y — 1/Enter disabled)", true),
                        (2, "3. No  (n / esc / Enter)", false),
                    ]
                } else {
                    vec![
                        (0, "1. Yes  (y)", false),
                        (1, "2. Yes, allow all for this session  (a)", false),
                        (2, "3. No  (n / esc)", false),
                    ]
                };
                for (idx, label, is_danger_yes) in choices {
                    rows.push(row(choice_row(idx, label, ask.sel == idx, is_danger_yes, inner), inner));
                }
            } else {
                let keys_str = if dangerous {
                    "(y)es approve dangerous · (n)o/esc deny · (always disabled)"
                } else {
                    "(y)es · (n)o/esc · (a)lways for this session"
                };
                let keys = trunc(keys_str, inner);
                let kcol = if dangerous { RED } else { PLUM_MUTED };
                rows.push(row(format!("{kcol}{keys}{RST}"), vis(&keys)));
            }
            caret = (1, 2);
        } else if self.reply.is_some() {
            let (lines, at, title) = self.question_rows(inner, max_h);
            for (line, lit) in lines {
                let line = row(glow::bar("", &line, inner), inner);
                rows.push(match line.strip_suffix(&format!("{border}│{RST}")).filter(|_| lit) {
                    Some(line) => format!("{line}{ACCENT}┃{RST}"),
                    None => line,
                });
            }
            caret = at;
            question = title;
        } else if self.input.is_empty() {
            let room = inner - mic_w;
            let hint = trunc(
                &if self.running { "type ahead; enter queues, ctrl+enter or alt+s sends now".into() } else { mods::placeholder() },
                room.saturating_sub(2),
            );
            let line = format!("{ACCENT}{BOLD}{}{RST} {PLUM_MUTED}{hint}{RST}", mods::prompt());
            rows.push(row(with_mic(line, 2 + vis(&hint)), inner));
            caret = (1, 4);
        } else {
            let max_in = MAX_INPUT_ROWS.min(max_h.saturating_sub(2).max(1));
            let (lines, cr, cc) = wrap_input_chips(
                &self.input,
                self.cur,
                (inner - mic_w).saturating_sub(2).max(1),
                &self.pastes,
                &self.images,
            );
            let first = cr.saturating_sub(max_in - 1).min(lines.len().saturating_sub(max_in));
            self.composer = (0, first, (inner - mic_w).saturating_sub(2).max(1));
            let last = (first + max_in).min(lines.len()) - 1;
            for (i, l) in lines.iter().enumerate().skip(first).take(max_in) {
                let lead = if i == 0 { format!("{ACCENT}{BOLD}{}{RST} ", mods::prompt()) } else { "  ".into() };
                rows.push(if i == last { row(with_mic(lead + l, 2 + vis(l)), inner) } else { row(lead + l, 2 + vis(l)) });
            }
            caret = (1 + cr - first, 4 + cc);
        }
        let label = if self.leaving.is_some() {
            format!("{border}{BOLD}exit{RST}")
        } else if self.ask.is_some() {
            format!("{border}{BOLD}permission{RST}")
        } else if self.reply.is_some() {
            format!("{border}{BOLD}{question}{RST}")
        } else {
            let mut tail = self.o.effort.as_ref().map(|e| format!(" · {e}")).unwrap_or_default();
            tail += if self.o.fast { " · fast" } else { "" };
            let name = trunc(&sanitize_raw(&self.o.model), w.saturating_sub(10 + vis(&tail)).max(1));
            touch(MODELS, &format!("{ACCENT}◉{RST} {BOLD}{LAVENDER}{name}{RST}{PLUM_MUTED}{tail}{RST}"))
        };
        let orbiting = (is_normal && self.running && !self.reduced_motion).then(|| self.started.elapsed().as_secs_f64());
        glow::close_box(&mut rows, w, border, &label, orbiting);
        (rows, caret.0, caret.1)
    }

    /// What the frame around the model's question holds: rows of `inner` columns and whether a
    /// scrollbar's thumb is beside them, the caret's (row, col) and the frame's title.
    fn question_rows(&mut self, inner: usize, max_h: usize) -> (Vec<(String, bool)>, (usize, usize), String) {
        let Some(rp) = &mut self.reply else { return (vec![], (1, 2), String::new()) };
        let n = rp.q.options.len();
        let text = wrap_capped(&reveal(&rp.q.text), inner, usize::MAX);
        let (mut options, mut picked) = (vec![], None);
        for (i, option) in rp.q.options.iter().enumerate() {
            let from = options.len();
            options.extend(option_rows(i, n, option, i == rp.sel, inner));
            if i == rp.sel {
                picked = Some((from, options.len()));
            }
        }

        // The own answer and the keys always show. The question and the options share the rest.
        let room = max_h.saturating_sub(3).max(1);
        let keys = room >= if n > 0 { 3 } else { 2 };
        let room = room - usize::from(keys);
        let below = options.len().min(room - text.len().min((room / 2).max(1)));
        let above = text.len().min(room - below);
        rp.scroll = rp.scroll.min(text.len() - above);
        let (from, to) = picked.unwrap_or((options.len(), options.len()));
        let last = to.saturating_sub(below);
        rp.top = rp.top.clamp(from.min(last), from.max(last)).min(options.len() - below);
        rp.cut = (from < rp.top, to > rp.top + below);

        let mut rows = vec![];
        for (i, line) in text.iter().skip(rp.scroll).take(above).enumerate() {
            rows.push((format!("{BOLD}{LAVENDER}{line}{RST}"), glow::thumb(i, above, rp.scroll, text.len())));
        }
        if n > 0 && above + below < room {
            rows.push((String::new(), false));
        }
        for (i, line) in options.iter().skip(rp.top).take(below).enumerate() {
            rows.push((line.clone(), glow::thumb(i, below, rp.top, options.len())));
        }

        let own = rp.own();
        let lead = match (n, own) {
            (0, _) => String::new(),
            (_, true) => format!("{ACCENT}{BOLD}❯{RST} "),
            _ => "  ".into(),
        };
        let left = vis(&lead) + 2;
        let avail = inner.saturating_sub(left).max(1);
        let mut caret = (rows.len() + 1, 2 + left);
        let line = if self.input.is_empty() && n > 0 {
            format!("{PLUM_MUTED}{}", trunc("type your own answer…", avail))
        } else {
            let chars = if rp.secret() { vec!['•'; self.input.len()] } else { self.input.clone() };
            let (shown, col) = slice_viewport_width(&chars, self.cur, avail);
            caret.1 += col;
            shown
        };
        let line = format!("{lead}{ACCENT}>{RST} {line}{RST}");
        let line = if n > 0 { touch(Hit::Answer(n), &glow::bar(if own { BG_SELECT } else { "" }, &line, inner)) } else { line };
        rows.push((line, false));

        let fits = |all: &[String], w: usize| all.iter().find(|s| vis(s) <= w).or(all.last()).cloned().unwrap_or_default();
        if keys {
            let range = if n == 1 { "1".into() } else { format!("1-{n}") };
            let tips = match (n, own, self.input.is_empty()) {
                (0, ..) => vec!["enter answers · esc declines".into(), "enter · esc".into()],
                (_, true, true) => vec!["↑/↓ select · esc declines".into(), "↑/↓ · esc".into()],
                (_, true, false) => vec!["↑/↓ select · enter answers · esc declines".into(), "enter · esc".into()],
                _ => vec![
                    format!("↑/↓ select · {range} jump · enter answers · esc declines"),
                    "↑/↓ select · enter answers · esc declines".into(),
                    "↑/↓ · enter · esc".into(),
                    "enter · esc".into(),
                ],
            };
            rows.push((hints(&fits(&tips, inner), " · ", LAVENDER, PLUM_MUTED), false));
        }

        let (mut titles, mut title) = (vec![], "question".to_string());
        titles.push(title.clone());
        if text.len() > above {
            titles.extend(["PgUp/PgDn".into(), "question · PgUp/PgDn".into()]);
            title += &format!(" · {}-{} of {} · PgUp/PgDn", rp.scroll + 1, rp.scroll + above, text.len());
            titles.push(title.clone());
        }
        if options.len() > below && !own {
            titles.push(format!("{title} · option {} of {n}", rp.sel + 1));
        }
        titles.reverse();
        // The frame leaves its title out when it's within 6 columns of the width.
        (rows, caret, fits(&titles, (inner + 4).saturating_sub(6)))
    }

    /// Seconds on the welcome atom's clock; reduced motion holds it at one moment.
    fn boot_time(&self) -> f64 {
        if self.reduced_motion { 6.5 } else { self.boot_at.elapsed().as_secs_f64() + self.spin.ahead }
    }

    fn welcome_rows(&self, w: usize, rows: usize) -> Vec<String> {
        let t_secs = self.boot_time();
        let boot_p = (t_secs / 0.85).clamp(0.0, 1.0);
        self.welcome_rows_at(w, rows, t_secs, boot_p)
    }

    fn welcome_rows_at(&self, w: usize, rows: usize, t_secs: f64, boot_p: f64) -> Vec<String> {
        let mut out = vec![String::new(); rows];
        if rows == 0 || w == 0 {
            return out;
        }
        let ver = env!("CARGO_PKG_VERSION");
        let model_clean = sanitize_raw(&self.o.model);
        let mut model_full = model_clean.to_string();
        if let Some(e) = &self.o.effort {
            model_full += &format!(" · {e}");
        }
        if self.o.fast {
            model_full += " · fast";
        }
        let branch_str = self
            .git_branch
            .as_deref()
            .filter(|b| !b.is_empty())
            .map(|b| format!(" ({})", sanitize_raw(b)));

        let center = |s: String, display_w: usize| -> String {
            let pad = w.saturating_sub(display_w) / 2;
            let full = format!("{}{s}", " ".repeat(pad));
            if vis(&full) > w { trunc_styled(&full, w) } else { full }
        };

        // Ultra-compact fallback when vertical space is very tight.
        if rows < 6 || w < 20 {
            let f = SPIN[((t_secs * 12.0) as usize) % SPIN.len()];
            let scol = fg_rgb(spectrum(t_secs * 0.3));
            let brand = format!("{BOLD}{}", gradient_text(&mods::brand(), t_secs * 0.25, 0.35));
            let l1 = format!("{scol}{f}{RST} {brand} {PLUM_MUTED}v{ver}{RST}");
            let mut block = vec![center(l1.clone(), vis(&l1))];
            if rows >= 2 {
                let m = trunc(&model_full, w.saturating_sub(2));
                let l2 = format!("{PLUM_MUTED}{m}{RST}");
                block.push(center(l2.clone(), vis(&l2)));
            }
            let top = rows.saturating_sub(block.len()) / 2;
            for (i, l) in block.into_iter().enumerate() {
                if top + i < rows {
                    out[top + i] = l;
                }
            }
            return out;
        }

        // Responsive 3D ASCII/Braille Atom dimensions.
        let (atom_cols, atom_rows) = if w >= 72 && rows >= 27 {
            (62usize, 18usize)
        } else if w >= 54 && rows >= 21 {
            (44usize, 13usize)
        } else if w >= 36 && rows >= 15 {
            (30usize, 10usize)
        } else if w >= 24 && rows >= 11 {
            (22usize, 7usize)
        } else {
            (14usize.min(w), 4usize)
        };

        let mut block: Vec<String> = Vec::new();
        let atom_pad = " ".repeat(w.saturating_sub(atom_cols) / 2);
        for line in render_ascii_atom(atom_cols, atom_rows, t_secs, boot_p, self.spin.lean) {
            let row = format!("{atom_pad}{}", touch(Hit::Atom, &line));
            block.push(if vis(&row) > w { trunc_styled(&row, w) } else { row });
        }

        // The wordmark, with a light passing over it.
        if w >= 22 && rows >= atom_rows + 6 {
            for (i, line) in ["▄▀█ ▀█▀ █▀█ █▀▄▀█", "█▀█  █  █▄█ █ ▀ █"].into_iter().enumerate() {
                let sweep = (t_secs * 700.0) as u128 + 160 - i as u128 * 60;
                block.push(center(shimmer_text(line, sweep, lerp_rgb(glow::NIGHT, glow(), boot_p), glow::WHITE), 17));
            }
            block.push(String::new());
        }

        // Where atom is running and what to try, resolving out of noise as it starts.
        let settled = |late: f64| (t_secs / 0.7 - late).clamp(0.0, 1.0);
        let info = |text: &str, late: f64| glow::decode(text, settled(late));
        let model = trunc(&model_full, w.saturating_sub(12 + ver.len()));
        let mut place = format!("{}{}", self.cwd, branch_str.unwrap_or_default());
        if self.models_loading {
            place += " · finding models…";
        } else if self.stats.limit > 0 {
            place += &format!(" · {} context", k(self.stats.limit));
        }
        let place = trunc(&place, w.saturating_sub(2));
        let tips = trunc("/review   /map   /lottery   @file   !cmd", w.saturating_sub(2));
        // They can be clicked once they are readable.
        let tips = if settled(0.8) < 1.0 { format!("{PLUM_FAINT}{}{RST}", info(&tips, 0.8)) } else { hints(&tips, "   ", PLUM_FAINT, PLUM_FAINT) };
        let model = touch(MODELS, &format!("{ACCENT}{BOLD}{}{RST}", info(&model, 0.2)));
        let lines = [
            format!("{BOLD}{LAVENDER}atom{RST} {PLUM_MUTED}v{ver} ·{RST} {model}"),
            format!("{PLUM_MUTED}{}{RST}", info(&place, 0.5)),
            String::new(),
            tips,
        ];
        let room = rows.saturating_sub(block.len());
        block.extend(lines.into_iter().take(if room == 3 { 2 } else { room }).map(|l| center(l.clone(), vis(&l))));

        let top = rows.saturating_sub(block.len()) / 2;
        for (i, l) in block.into_iter().enumerate() {
            if top + i < rows {
                out[top + i] = l;
            }
        }
        out
    }

    /// The visible transcript rows, re-rendering only items that changed.
    fn viewport(&mut self, w: usize, rows: usize) -> Vec<String> {
        self.view_rows.clear();
        if self.items.is_empty() {
            (self.scroll, self.scroll_max, self.glide, self.anchor, self.hold) = (0, 0, 0.0, None, None);
            // There is nothing to select.
            (self.view_map.start, self.view_map.rows, self.view_map.width) = (0, 0, 0);
            if !self.reduced_motion {
                let off = |at: usize, len: usize| (2.0 * at as f64 / len.max(1) as f64 - 1.0).clamp(-1.0, 1.0);
                let pull = self.pointer.at.map_or((0.0, 0.0), |(x, y)| (off(x, w), off(y.saturating_sub(self.view_map.top), rows)));
                self.spin.turn(self.attended(), pull);
            }
            return self.welcome_rows(w, rows);
        }

        // Reveal streamed text at an even pace on safe word/newline boundaries.
        let dt = self.last_reveal.elapsed().as_secs_f64().min(0.1);
        self.last_reveal = Instant::now();
        // The last column is the scrollbar's.
        let iw = w.saturating_sub(1).max(1);
        let last = self.items.len() - 1;
        let mut after_note = false;
        for (index, it) in self.items.iter_mut().enumerate() {
            let len = it.text_len();
            if it.shown < len {
                let step = (dt * 1500.0).max((len - it.shown) as f64 * dt / 0.2).ceil() as usize;
                let raw_target = (it.shown + step.max(1)).min(len);
                let text = match &it.kind {
                    Kind::Text(t) | Kind::Think { text: t, .. } => t.as_str(),
                    _ => "",
                };
                it.shown = if self.reduced_motion { len } else { snap_reveal(text, raw_target) };
                self.revealed_at = Some(self.last_reveal);
                it.w = 0;
            }
            // Cooled down: one last render in the resting colours.
            if it.done_at.is_some_and(|t| t.elapsed() >= TOOL_COOL) {
                (it.done_at, it.w) = (None, 0);
            }
            let note = matches!(it.kind, Kind::Note(_) | Kind::Error(_));
            if it.w != iw || it.live() || it.animating() {
                let flipped = it.flipped;
                render_item(it, iw, self.expand ^ flipped, self.expand_tools ^ flipped);
                // Notes in a row stay together.
                if note && !after_note {
                    it.lines.insert(0, String::new());
                }
                it.w = iw;
            }
            after_note = note;
            // A finished reply is drawn from `lines`; its streaming rows would be a second copy.
            if (index < last || !self.running) && !it.revealing() {
                it.cache = None;
            }
        }
        let shown = self.place(iw, rows, dt);
        let start = self.view_map.start;

        let mut out = Vec::with_capacity(rows);
        let mut at = 0;
        for (index, it) in self.items.iter().enumerate() {
            let left = (start + rows).saturating_sub(at.max(start));
            for (line, text) in it.lines.iter().enumerate().skip(start.saturating_sub(at)).take(left) {
                out.push(text.clone());
                self.view_rows.push(Some((index, line)));
            }
            at += it.lines.len();
            if at >= start + rows {
                break;
            }
        }
        // Keep the task visible when its calls fill the live viewport.
        if shown == 0
            && rows > 1
            && let Some(&Some((item, _))) = self.view_rows.first()
            && matches!(self.items[item].kind, Kind::Tool { grouped: true, .. })
            && let Some(group) = self.items[..item].iter().rposition(|it| matches!(it.kind, Kind::Group { .. }))
            && let Some(title) = self.items[group].lines.last()
        {
            out[0] = title.clone();
            self.view_rows[0] = Some((group, self.items[group].lines.len() - 1));
        }
        out.resize(rows, String::new());
        self.view_rows.resize(rows, None);
        for (y, row) in out.iter_mut().enumerate() {
            let hit = self.view_rows[y].map(|(i, _)| i).filter(|&i| !row.is_empty() && self.items[i].folds());
            if hit.is_some() || self.scroll_max > 0 {
                row.push_str(&format!("{RST}{}", " ".repeat(iw.saturating_sub(vis(row)))));
            }
            if let Some(i) = hit {
                *row = touch(Hit::Item(i), row);
            }
            if self.scroll_max > 0 {
                row.push_str(&self.bar_cell(y));
            }
        }
        out
    }

    /// Settles which transcript lines are in view after what changed since the last frame, and
    /// moves a glide on by `dt`. Returns how many rows are hidden below.
    fn place(&mut self, iw: usize, rows: usize, dt: f64) -> usize {
        let above = |item: usize| self.items[..item].iter().map(|it| it.lines.len()).sum::<usize>();
        let max = above(self.items.len()).saturating_sub(rows);
        let known = |item: usize| item < self.items.len();
        if let Some((item, line, row)) = self.hold.take().filter(|h| known(h.0)) {
            // A clicked entry stays under the pointer, unless what it opened needs the room.
            let grouped = |it: &&Item| matches!(it.kind, Kind::Tool { grouped: true, .. });
            let calls = if matches!(self.items[item].kind, Kind::Group { .. }) { self.items[item + 1..].iter().take_while(grouped).count() } else { 0 };
            let kept = (above(item) + line.min(self.items[item].lines.len().saturating_sub(1))).saturating_sub(row).min(max);
            let title = above(item) + usize::from(self.items[item].lines.first().is_some_and(String::is_empty));
            let top = above(item + 1 + calls).saturating_sub(rows).min(title).clamp(kept, max);
            self.scroll = max - top;
            self.glide = if self.reduced_motion { 0.0 } else { (top - kept) as f64 };
        } else if let Some(a) = self.anchor.filter(|a| self.scroll > 0 && known(a.item)) {
            // Scrolled away from the end: the same line stays at the top, whatever changes around it.
            let n = self.items[a.item].lines.len();
            let line = if self.view_map.width != iw { a.line * n / a.of.max(1) } else { a.line.min(n.saturating_sub(1)) };
            self.scroll = (max + self.scroll).saturating_sub(above(a.item) + line + a.scroll);
        }
        self.scroll = self.scroll.min(max);
        self.glide *= (-dt.min(FRAME.as_secs_f64()) / 0.045).exp();
        if self.glide.abs() < 0.5 {
            self.glide = 0.0;
        }
        let shown = ((self.scroll as f64 + self.glide).round().max(0.0) as usize).min(max);
        (self.view_map.start, self.view_map.rows, self.view_map.width, self.scroll_max) = (max - shown, rows, iw, max);

        self.anchor = None;
        let mut line = max - self.scroll;
        for (item, it) in self.items.iter().enumerate() {
            let of = it.lines.len();
            if line < of {
                self.anchor = Some(Anchor { item, line, of, scroll: self.scroll });
                break;
            }
            line -= of;
        }
        shown
    }
}

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

trait NewsLike {
    fn has_news(&self) -> bool;
    fn news_detail(&self) -> Option<String>;
}

impl NewsLike for bool {
    fn has_news(&self) -> bool {
        *self
    }

    fn news_detail(&self) -> Option<String> {
        None
    }
}

impl NewsLike for Vec<String> {
    fn has_news(&self) -> bool {
        !self.is_empty()
    }

    fn news_detail(&self) -> Option<String> {
        (!self.is_empty()).then(|| self.join(" · "))
    }
}

/// Display-width-aware horizontal viewport slice for single-line reply input.
fn slice_viewport_width(chars: &[char], cur: usize, avail: usize) -> (String, usize) {
    let cur = cur.min(chars.len());
    let avail = avail.max(1);
    let max_before = avail.saturating_sub(1);
    let mut from = cur;
    let mut w_before = 0usize;
    while from > 0 {
        let ch_w = cw(chars[from - 1]);
        if w_before + ch_w > max_before {
            break;
        }
        from -= 1;
        w_before += ch_w;
    }
    let mut shown = String::new();
    let mut w_used = 0usize;
    for &ch in &chars[from..] {
        let ch_w = cw(ch);
        if w_used + ch_w > avail {
            break;
        }
        shown.push(ch);
        w_used += ch_w;
    }
    (shown, w_before)
}

#[cfg(test)]
thread_local! {
    /// Tests read what would have been copied; the real clipboard is never touched.
    static COPIED: std::cell::RefCell<String> = const { std::cell::RefCell::new(String::new()) };
}

#[cfg(test)]
fn copy_to_clipboard(text: &str) {
    COPIED.with(|c| *c.borrow_mut() = text.to_string());
}

/// Copy text to clipboard via OSC 52 + best-effort native clipboard tool.
#[cfg(not(test))]
fn copy_to_clipboard(text: &str) {
    // 1. OSC 52 (works over SSH/tmux/modern terminals, capped at ~74KB encoded).
    if std::env::var("TERM").ok().as_deref() != Some("dumb") && text.len() <= 55_000 {
        let b64 = crate::media::base64(text.as_bytes());
        let mut out = std::io::stdout();
        let _ = write!(out, "\x1b]52;c;{b64}\x07");
        let _ = out.flush();
    }
    // 2. Native clipboard command on a detached thread so UI never blocks.
    let owned = text.to_string();
    thread::spawn(move || {
        // clip.exe reads its input in the console code page unless it starts with
        // a UTF-16 byte-order mark: UTF-8 bytes came out as mojibake.
        let utf16: Vec<u8> = [0xFF, 0xFE].into_iter().chain(owned.encode_utf16().flat_map(u16::to_le_bytes)).collect();
        let try_cmd = |cmd: &str, args: &[&str]| -> bool {
            let mut c = std::process::Command::new(cmd);
            c.args(args).stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt as _;
                c.creation_flags(0x0800_0000); // CREATE_NO_WINDOW: never touch atom's console
            }
            let Ok(mut child) = c.spawn() else {
                return false;
            };
            if let Some(mut stdin) = child.stdin.take() {
                let _ = stdin.write_all(if cmd.starts_with("clip") { &utf16 } else { owned.as_bytes() });
            }
            child.wait().map(|s| s.success()).unwrap_or(false)
        };
        if cfg!(target_os = "macos") {
            let _ = try_cmd("pbcopy", &[]);
        } else if cfg!(windows) {
            let _ = try_cmd("clip", &[]);
        } else if !try_cmd("wl-copy", &[]) && !try_cmd("xclip", &["-selection", "clipboard"]) && !try_cmd("xsel", &["--clipboard", "--input"]) {
            let _ = try_cmd("clip.exe", &[]);
        }
    });
}

/// Extract the last fenced code block body from a Markdown message.
fn extract_last_code_block(md: &str) -> Option<String> {
    let mut fence: Option<(char, usize)> = None;
    let mut current: Vec<&str> = Vec::new();
    let mut last: Option<String> = None;
    for line in md.lines() {
        let t = line.trim_start();
        if let Some((fc, fl)) = fence {
            let run = t.chars().take_while(|&c| c == fc).count();
            if run >= fl && t[run * fc.len_utf8()..].trim().is_empty() {
                last = Some(current.join("\n"));
                current.clear();
                fence = None;
            } else {
                current.push(line);
            }
        } else if let Some((fc, fl, _)) = parse_fence_open(t) {
            fence = Some((fc, fl));
            current.clear();
        }
    }
    if fence.is_some() && !current.is_empty() {
        last = Some(current.join("\n"));
    }
    last
}

fn upto(s: &str, n: usize) -> &str {
    let mut n = n.min(s.len());
    while !s.is_char_boundary(n) {
        n -= 1;
    }
    &s[..n]
}

/// Advance reveal byte index to a safe word/newline boundary so streaming never flashes raw partial markdown tokens.
fn snap_reveal(s: &str, target: usize) -> usize {
    if target >= s.len() {
        return s.len();
    }
    let mut pos = target;
    while pos < s.len() && !s.is_char_boundary(pos) {
        pos += 1;
    }
    if pos >= s.len() {
        return s.len();
    }
    // Look ahead slightly for whitespace/newline to complete the current word or delimiter.
    let mut scan = pos;
    let limit = (pos + 28).min(s.len());
    while scan < limit {
        let ch = s[scan..].chars().next().unwrap();
        let next = scan + ch.len_utf8();
        if ch == '\n' {
            return scan;
        }
        if ch == ' ' || ch == '\t' {
            return next;
        }
        scan = next;
    }
    pos
}

/// Find the last `\n\n` block boundary in `tail` where no fenced code block is open
/// and non-newline content follows (so trailing blank lines stay aligned with one-shot rendering).
fn find_finalize_cut(tail: &str) -> Option<usize> {
    let bytes = tail.as_bytes();
    let mut fence: Option<(char, usize)> = None;
    let mut pos = 0usize;
    let mut prev_blank = false;
    let mut last_safe: Option<usize> = None;

    while pos < bytes.len() {
        let nl = bytes[pos..].iter().position(|&b| b == b'\n').map_or(bytes.len(), |i| pos + i);
        let line = &tail[pos..nl];
        let trimmed = line.trim_start();
        let has_nl = nl < bytes.len();
        let next_pos = if has_nl { nl + 1 } else { nl };

        if let Some((fc, fl)) = fence {
            let run = trimmed.chars().take_while(|&c| c == fc).count();
            if run >= fl && trimmed[run * fc.len_utf8()..].trim().is_empty() {
                fence = None;
            }
            prev_blank = false;
        } else if let Some((fc, fl, _)) = parse_fence_open(trimmed) {
            fence = Some((fc, fl));
            prev_blank = false;
        } else if line.is_empty() {
            if prev_blank {
                // Consecutive blank lines extend the paragraph break.
                if next_pos < bytes.len() && !bytes[next_pos..].iter().all(|&b| b == b'\n') {
                    last_safe = Some(next_pos);
                }
            } else if pos > 0 && has_nl {
                // First blank line after content -> safe cut right after this newline if content follows.
                if next_pos < bytes.len() && !bytes[next_pos..].iter().all(|&b| b == b'\n') {
                    last_safe = Some(next_pos);
                }
                prev_blank = true;
            }
        } else {
            prev_blank = false;
        }
        pos = next_pos;
    }
    last_safe
}

/// What an entry's first row and the rows under it start with: its mark in column 2 and the text
/// in column 4, or two columns less in a narrow window.
fn leads(mark: &str, w: usize) -> (String, String) {
    let edge = " ".repeat(text_at(w) - 2);
    (aside(&format!("{edge}{mark}{RST} ")), aside(&format!("{edge}  ")))
}

fn text_at(w: usize) -> usize {
    if w < 60 { 2 } else { 4 }
}

/// Ties a row to the title above it, bending into the last one.
fn rail(last: bool) -> String {
    aside(&format!("  {PLUM_FAINT}{}{RST} ", if last { '╰' } else { '│' }))
}

fn render_item(it: &mut Item, w: usize, expand: bool, expand_tools: bool) {
    let Kind::Text(t) = &it.kind else {
        it.lines = render(&it.kind, w, it.shown, it.done_at, expand, expand_tools);
        return;
    };
    let tw = w.saturating_sub(text_at(w)).max(1);
    let (first, rest) = leads(&format!("{ACCENT}{BOLD}●"), w);
    let visible = upto(t, it.shown);
    // Incremental paragraph caching for O(1) streaming renders.
    let cache_ok = it
        .cache
        .as_ref()
        .is_some_and(|c| c.w == w && c.expand == expand && c.prefix_bytes <= visible.len());
    if !cache_ok {
        it.cache = Some(StreamCache {
            prefix_lines: vec![String::new()],
            prefix_bytes: 0,
            w,
            expand,
        });
    }
    let cache = it.cache.as_mut().unwrap();
    let add = |v: &mut Vec<String>, rendered: Vec<String>| {
        for r in rendered {
            v.push(format!("{}{r}", if v.len() == 1 { &first } else { &rest }));
        }
    };
    let tail = &visible[cache.prefix_bytes..];
    if let Some(cut) = find_finalize_cut(tail) {
        // The chunk always ends with '\n'; split without losing the trailing blank separator row(s).
        let clean = sanitize_raw(&tail[..cut - 1]);
        let lines: Vec<&str> = clean.split('\n').collect();
        add(&mut cache.prefix_lines, render_md_lines(&lines, tw));
        cache.prefix_bytes += cut;
    }
    let active = sanitize_raw(visible[cache.prefix_bytes..].trim_end_matches('\n'));
    let lines: Vec<&str> = active.split('\n').collect();
    let mut v = cache.prefix_lines.clone();
    add(&mut v, render_md_lines(&lines, tw));
    // A cursor strictly while text is still being revealed.
    if it.shown < t.len()
        && let Some(last) = v.last_mut()
        && vis(last) < w
    {
        last.push_str(&format!("{ACCENT}{BOLD}▍{RST}"));
    }
    it.lines = v;
}

fn render(
    k: &Kind,
    w: usize,
    shown: usize,
    done_at: Option<Instant>,
    expand: bool,
    expand_tools: bool,
) -> Vec<String> {
    let tw = w.saturating_sub(text_at(w)).max(1);
    let mut v = vec![];
    match k {
        Kind::Think { text, start, end } => {
            let secs = end.unwrap_or_else(Instant::now).duration_since(*start).as_secs_f32();
            let body = sanitize_raw(upto(text, shown).trim());
            // Under the title, beside a rail.
            let bw = w.saturating_sub(4).max(1);
            match end {
                // Short silent thinking isn't worth a line.
                Some(_) if body.is_empty() && secs < 1.5 => return v,
                None => {
                    let rows: Vec<String> = body.lines().filter(|l| !l.trim().is_empty()).flat_map(|l| wrap(l, bw)).collect();
                    let ms = start.elapsed().as_millis();
                    v.push(String::new());
                    let label = trunc(&format!("Thinking… {secs:.0}s"), bw);
                    let label = if still() { format!("{LAVENDER}{label}{RST}") } else { shimmer_text(&label, ms, dim(0.15), glow::WHITE) };
                    v.push(trunc_styled(&format!("{}{label}", aside(&format!("{} ", mini_atom(ms)))), w));
                    let from = if expand { 0 } else { rows.len().saturating_sub(4) };
                    v.extend(rows[from..].iter().map(|r| trunc_styled(&format!("{}{PLUM_MUTED}{ITALIC}{r}{RST}", rail(false)), w)));
                }
                Some(_) => {
                    let hint = if body.is_empty() || expand { "" } else { " · ctrl+o to expand" };
                    let title = trunc(&format!("Thought for {secs:.0}s"), tw);
                    let hint = trunc(hint, tw.saturating_sub(vis(&title)));
                    v.push(String::new());
                    v.push(format!("{}{PLUM_MUTED}{title}{PLUM_FAINT}{hint}{RST}", leads(&format!("{PLUM_MUTED}✻"), w).0));
                    if expand && !body.is_empty() {
                        // Preserve paragraph blank lines and render Markdown inside expanded thinking!
                        v.extend(render_md(&body, bw).iter().map(|r| trunc_styled(&format!("{}{DIM}{r}{RST}", rail(false)), w)));
                    }
                }
            }
        }
        Kind::User(t) => {
            let clean = sanitize_raw(t);
            let mut rows: Vec<String> = clean.lines().flat_map(|l| wrap(l, w.saturating_sub(5).max(1))).collect();
            rows.resize(rows.len().max(1), String::new());
            v.push(String::new());
            for (i, r) in rows.iter().enumerate() {
                let (edge, mark) = if i == 0 { (VIOLET, '❯') } else { (VIOLET_DEEP, ' ') };
                let lead = aside(&format!("{edge}{BOLD}┃{RST} {ACCENT}{BOLD}{mark}{RST} "));
                v.push(glow::bar(BG_VELVET, &format!("{lead}{LAVENDER}{}{RST}", strip_ansi(r)), w));
            }
        }
        Kind::Text(_) => unreachable!("drawn by render_item"),
        Kind::Tool { grouped: true, name, input, wait, start, done, .. } if !expand_tools => {
            v.push(member_line(name, input, wait.as_ref(), *start, done.as_ref(), w));
        }
        // A call opened inside its group stays on its row.
        Kind::Tool { name, input, wait: Some(st), grouped, .. } => {
            v.extend((!grouped).then(String::new));
            v.push(wait_line(name, input, st, w));
        }
        Kind::Group { label, start, stats } => {
            v.push(String::new());
            v.push(group_line(label, *start, stats, w, expand_tools));
        }
        Kind::Tool { name, input, start, dur, tail, done, grouped, .. } => {
            v.extend((!grouped).then(String::new));
            v.extend(tool_lines_ex(
                name,
                input,
                *start,
                *dur,
                done_at,
                tail,
                done.as_ref(),
                w,
                expand_tools,
            ));
        }
        Kind::Note(s) => {
            let (first, rest) = leads(&format!("{PLUM_FAINT}·"), w);
            for r in sanitize_raw(s).lines().flat_map(|l| wrap(l, tw)) {
                v.push(format!("{}{PLUM_MUTED}{r}{RST}", if v.is_empty() { &first } else { &rest }));
            }
        }
        Kind::Error(s) => {
            let (first, rest) = leads(&format!("{RED}{BOLD}✗"), w);
            for r in sanitize_raw(s).lines().take(20).flat_map(|l| wrap(l, tw)) {
                v.push(format!("{}{RED}{r}{RST}", if v.is_empty() { &first } else { &rest }));
            }
        }
    }
    v
}

fn fmt_dur(d: Duration) -> String {
    let ms = d.as_millis();
    if ms < 1000 {
        format!("{}ms", ms.max(1))
    } else if ms < 60_000 {
        format!("{:.1}s", d.as_secs_f64())
    } else {
        let s = d.as_secs();
        format!("{}m{:02}s", s / 60, s % 60)
    }
}

fn lsp_badge(servers: &[String], w: usize) -> Option<String> {
    if servers.is_empty() {
        return None;
    }
    let label = if w >= 110 && servers.len() == 1 {
        let short = match servers[0].as_str() {
            "typescript-language-server" => "ts-lsp",
            "basedpyright-langserver" => "basedpyright",
            "pyright-langserver" => "pyright",
            other => other,
        };
        format!("⌘ {}", trunc(short, 16))
    } else if servers.len() > 1 && w >= 100 {
        format!("⌘ {} lsp", servers.len())
    } else {
        "⌘ lsp".to_string()
    };
    Some(format!("{CYAN}{label}{RST}"))
}

fn tool_badge(name: &str) -> (&'static str, &'static str) {
    match name {
        "read" => ("◈", CYAN),
        "edit" => ("✎", ORCHID),
        "write" => ("✚", GREEN),
        "patch" => ("⇄", ORCHID),
        "bash" => ("❯", VIOLET),
        "elevate" => ("⇧", YELLOW),
        "python" => ("λ", YELLOW),
        "grep" | "glob" => ("⌕", CYAN),
        "symbol" => ("⌘", CYAN),
        "memory" => ("✦", ORCHID),
        "fetch" | "search" => ("◎", LAVENDER),
        "files" => ("⊞", ORCHID),
        "todo" => ("☑", GREEN),
        "task" | "agent" => ("⚛", PINK_GLOW),
        "peer" => ("⇄", CYAN),
        n if n.starts_with("mcp__") => ("❖", ORCHID),
        _ => ("◆", ACCENT),
    }
}

/// Parse starting `(old_line, new_line)` numbers from a unified diff hunk header `@@ -a[,b] +c[,d] @@`.
fn parse_hunk_starts(line: &str) -> Option<(usize, usize)> {
    let rest = line.strip_prefix("@@ ")?;
    let mut parts = rest.split_whitespace();
    let old_tok = parts.next()?.strip_prefix('-')?;
    let new_tok = parts.next()?.strip_prefix('+')?;
    let old_s = old_tok.split(',').next()?.parse::<usize>().ok()?;
    let new_s = new_tok.split(',').next()?.parse::<usize>().ok()?;
    Some((old_s, new_s))
}

/// Render unified diff lines into sleek line-numbered, subtly background-tinted rows within `lw` columns.
/// Lines that don't fit are cut, or wrapped when `whole`, as someone about to approve them must see all.
/// Returns `(rendered_rows, total_added, total_removed, total_lines)`.
fn render_diff_card_lines(diff_lines: &[String], lw: usize, cap: usize, whole: bool) -> (Vec<String>, usize, usize, usize) {
    let lw = lw.max(1);
    let mut added = 0usize;
    let mut removed = 0usize;
    for raw in diff_lines {
        if raw.starts_with('+') && !raw.starts_with("+++ ") {
            added += 1;
        } else if raw.starts_with('-') && !raw.starts_with("--- ") {
            removed += 1;
        }
    }

    let fit = |l: &str, w: usize| if whole { wrap(l, w).iter().map(|r| strip_ansi(r)).collect() } else { vec![trunc(l, w)] };
    // Only the first row of a wrapped line has its number.
    let number = |n: Option<usize>, row: usize| n.filter(|_| row == 0).map_or_else(|| "    ".into(), |v| format!("{v:>4}"));
    let show_gutter = lw >= 20;
    let code_w = if show_gutter { lw - 7 } else { lw };
    let mut old_ln: Option<usize> = None;
    let mut new_ln: Option<usize> = None;
    let mut out = Vec::with_capacity(diff_lines.len().min(cap));

    for raw in diff_lines.iter().take(cap) {
        let clean = sanitize_raw(raw);
        let l = clean.as_ref();
        if l.starts_with("+++ ") || l.starts_with("--- ") {
            out.extend(fit(l, lw).iter().map(|t| format!("{BOLD}{LAVENDER}{t}{RST}")));
        } else if l.starts_with("@@ ") {
            if let Some((os, ns)) = parse_hunk_starts(l) {
                old_ln = Some(os);
                new_ln = Some(ns);
            } else {
                old_ln = None;
                new_ln = None;
            }
            for t in fit(l, lw.saturating_sub(2).max(1)) {
                let used = 1 + vis(&t);
                let pad = " ".repeat(lw.saturating_sub(used));
                let row = format!("{BG_DIFF_HUNK}{CYAN}{BOLD} {t}{pad}{RST}");
                out.push(if vis(&row) > lw { trunc_styled(&row, lw) } else { row });
            }
        } else if l.starts_with('-') {
            for (i, t) in fit(l, code_w).iter().enumerate() {
                let gutter = if show_gutter {
                    aside(&format!("{RED}{DIM}{}{RST}{PLUM_FAINT} │ {RST}", number(old_ln, i)))
                } else {
                    String::new()
                };
                let pad = " ".repeat(code_w.saturating_sub(vis(t)));
                let row = format!("{gutter}{BG_DIFF_DEL}{RED}{t}{pad}{RST}");
                out.push(if vis(&row) > lw { trunc_styled(&row, lw) } else { row });
            }
            if let Some(v) = &mut old_ln {
                *v += 1;
            }
        } else if l.starts_with('+') {
            for (i, t) in fit(l, code_w).iter().enumerate() {
                let gutter = if show_gutter {
                    aside(&format!("{GREEN}{DIM}{}{RST}{PLUM_FAINT} │ {RST}", number(new_ln, i)))
                } else {
                    String::new()
                };
                let pad = " ".repeat(code_w.saturating_sub(vis(t)));
                let row = format!("{gutter}{BG_DIFF_ADD}{GREEN}{t}{pad}{RST}");
                out.push(if vis(&row) > lw { trunc_styled(&row, lw) } else { row });
            }
            if let Some(v) = &mut new_ln {
                *v += 1;
            }
        } else {
            for (i, t) in fit(l, code_w).iter().enumerate() {
                let gutter = if show_gutter {
                    aside(&format!("{PLUM_FAINT}{} │ {RST}", number(new_ln.or(old_ln), i)))
                } else {
                    String::new()
                };
                let row = format!("{gutter}{DIM}{t}{RST}");
                out.push(if vis(&row) > lw { trunc_styled(&row, lw) } else { row });
            }
            if let Some(v) = &mut old_ln {
                *v += 1;
            }
            if let Some(v) = &mut new_ln {
                *v += 1;
            }
        }
    }

    (out, added, removed, diff_lines.len())
}

fn highlight_grep_line(raw: &str, lw: usize) -> String {
    let bytes = raw.as_bytes();
    // Skip Windows drive letter prefix like `C:\...` when scanning for `path:line:`.
    let start_scan = if bytes.len() > 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        2
    } else {
        0
    };
    if let Some(rel1) = raw[start_scan..].find(':') {
        let c1 = start_scan + rel1;
        if let Some(rel2) = raw[c1 + 1..].find(':') {
            let c2 = c1 + 1 + rel2;
            let ln = &raw[c1 + 1..c2];
            if !ln.is_empty() && ln.bytes().all(|b| b.is_ascii_digit()) {
                let path = &raw[..c1];
                let rest = &raw[c2 + 1..];
                let pfx = format!("{path}:{ln}:");
                if vis(&pfx) + 2 < lw {
                    let r_disp = trunc(rest, lw.saturating_sub(vis(&pfx)));
                    return format!("{CYAN}{path}{RST}{PLUM_FAINT}:{ln}:{RST}{r_disp}");
                }
            }
        }
    }
    format!("{PLUM_MUTED}{}{RST}", trunc(raw, lw))
}

fn colorize_diff_line(raw_line: &str, max_w: usize) -> String {
    let clean = sanitize_raw(raw_line);
    let t = trunc(&clean, max_w);
    if t.starts_with("+++ ") || t.starts_with("--- ") {
        format!("{BOLD}{LAVENDER}{t}{RST}")
    } else if t.starts_with("@@ ") {
        format!("{BG_DIFF_HUNK}{CYAN}{BOLD}{t}{RST}")
    } else if t.starts_with('+') {
        format!("{BG_DIFF_ADD}{GREEN}{t}{RST}")
    } else if t.starts_with('-') {
        format!("{BG_DIFF_DEL}{RED}{t}{RST}")
    } else {
        format!("{DIM}{t}{RST}")
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NoticeKind {
    LspHeader,
    LspError,
    LspWarn,
    LspMore,
    CallerHeader,
    CallerRef,
}

fn is_post_edit_notice_start(raw: &str) -> bool {
    raw.starts_with("[lsp diagnostics")
        || raw.starts_with("[caller impact:")
        || raw.starts_with("[atom: signature of")
}

fn classify_lsp_diag_line(trimmed: &str) -> NoticeKind {
    if trimmed.starts_with('…') || trimmed.starts_with("...") {
        return NoticeKind::LspMore;
    }
    let Some((loc, rest)) = trimmed.split_once(char::is_whitespace) else {
        return NoticeKind::LspMore;
    };
    let Some((ln, col)) = loc.split_once(':') else {
        return NoticeKind::LspMore;
    };
    if ln.is_empty()
        || col.is_empty()
        || !ln.bytes().all(|b| b.is_ascii_digit())
        || !col.bytes().all(|b| b.is_ascii_digit())
    {
        return NoticeKind::LspMore;
    }
    let sev = rest.trim_start().to_ascii_lowercase();
    if sev.starts_with("error:") || sev.starts_with("error[") {
        NoticeKind::LspError
    } else if sev.starts_with("warning:")
        || sev.starts_with("warning[")
        || sev.starts_with("warn:")
        || sev.starts_with("warn[")
    {
        NoticeKind::LspWarn
    } else {
        NoticeKind::LspMore
    }
}

/// Extract post-edit `[lsp diagnostics ...]`, `[caller impact: ...]`, and `[atom: signature of ...]`
/// blocks starting strictly at column 0 from tool output. Returns `(notice_lines, error_count)`.
fn extract_post_edit_notices(clean_out: &str) -> (Vec<(NoticeKind, String)>, usize) {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Block {
        None,
        Lsp,
        Caller,
    }
    let mut out = Vec::new();
    let mut errs = 0usize;
    let mut block = Block::None;

    for raw in clean_out.lines() {
        let trimmed = raw.trim();
        if raw.starts_with("[lsp diagnostics") {
            block = Block::Lsp;
            out.push((NoticeKind::LspHeader, raw.trim_end().to_string()));
            continue;
        }
        if raw.starts_with("[caller impact:") || raw.starts_with("[atom: signature of") {
            block = Block::Caller;
            out.push((NoticeKind::CallerHeader, raw.trim_end().to_string()));
            continue;
        }
        match block {
            Block::None => {}
            Block::Lsp => {
                if trimmed.is_empty()
                    || raw.starts_with("@@ ")
                    || raw.starts_with("--- ")
                    || raw.starts_with("+++ ")
                {
                    block = Block::None;
                } else {
                    let kind = classify_lsp_diag_line(trimmed);
                    if kind == NoticeKind::LspError {
                        errs += 1;
                    }
                    out.push((kind, trimmed.to_string()));
                }
            }
            Block::Caller => {
                if trimmed.is_empty()
                    || raw.starts_with("@@ ")
                    || raw.starts_with("--- ")
                    || raw.starts_with("+++ ")
                {
                    block = Block::None;
                } else {
                    out.push((NoticeKind::CallerRef, trimmed.to_string()));
                }
            }
        }
    }
    (out, errs)
}

fn style_lsp_diag_line(trimmed: &str, lw: usize, is_warn: bool) -> String {
    let col = if is_warn { YELLOW } else { RED };
    let avail = lw.saturating_sub(2);
    if avail == 0 {
        return format!("{col}{}{RST}", trunc(trimmed, lw));
    }
    if let Some((loc, rest)) = trimmed.split_once(char::is_whitespace) {
        let rest_t = rest.trim_start();
        if let Some((tag, msg)) = rest_t.split_once(": ") {
            let pfx = format!("{loc} {tag}: ");
            if vis(&pfx) + 2 < avail {
                let msg_cut = trunc(msg, avail.saturating_sub(vis(&pfx)));
                let row = format!("  {PLUM_MUTED}{loc}{RST} {col}{BOLD}{tag}:{RST} {col}{msg_cut}{RST}");
                return if vis(&row) > lw { trunc_styled(&row, lw) } else { row };
            }
        }
    }
    format!("  {col}{}{RST}", trunc(trimmed, avail))
}

fn style_caller_ref_line(trimmed: &str, lw: usize) -> String {
    let avail = lw.saturating_sub(2);
    if avail == 0 {
        return format!("{CYAN}{}{RST}", trunc(trimmed, lw));
    }
    let bytes = trimmed.as_bytes();
    let start_scan = if bytes.len() > 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' { 2 } else { 0 };
    if let Some(rel1) = trimmed[start_scan..].find(':') {
        let c1 = start_scan + rel1;
        if let Some(rel2) = trimmed[c1 + 1..].find(':') {
            let c2 = c1 + 1 + rel2;
            let ln = &trimmed[c1 + 1..c2];
            if !ln.is_empty() && ln.bytes().all(|b| b.is_ascii_digit()) {
                let pfx = format!("{}:{ln}:", &trimmed[..c1]);
                let rest = &trimmed[c2 + 1..];
                if vis(&pfx) + 2 < avail {
                    let r_disp = trunc(rest, avail.saturating_sub(vis(&pfx)));
                    let row = format!("  {CYAN}{pfx}{RST}{r_disp}");
                    return if vis(&row) > lw { trunc_styled(&row, lw) } else { row };
                }
            }
        }
    }
    let row = format!("  {CYAN}{}{RST}", trunc(trimmed, avail));
    if vis(&row) > lw { trunc_styled(&row, lw) } else { row }
}

fn render_post_edit_notices(notices: &[(NoticeKind, String)], lw: usize, expand_tools: bool) -> Vec<String> {
    let cap = if expand_tools { 40 } else { 8 };
    let mut rows = Vec::with_capacity(notices.len().min(cap) + 1);
    for (kind, text) in notices.iter().take(cap) {
        let row = match kind {
            NoticeKind::LspHeader => format!("{RED}{BOLD}{}{RST}", trunc(text, lw)),
            NoticeKind::LspError => style_lsp_diag_line(text, lw, false),
            NoticeKind::LspWarn => style_lsp_diag_line(text, lw, true),
            NoticeKind::LspMore => format!("  {PLUM_MUTED}{}{RST}", trunc(text, lw.saturating_sub(2))),
            NoticeKind::CallerHeader => format!("{ORCHID}{BOLD}{}{RST}", trunc(text, lw)),
            NoticeKind::CallerRef => style_caller_ref_line(text, lw),
        };
        rows.push(if vis(&row) > lw { trunc_styled(&row, lw) } else { row });
    }
    if notices.len() > cap {
        let rem = notices.len() - cap;
        let hint = if expand_tools { "" } else { " · ctrl+e to expand" };
        rows.push(format!("{PLUM_MUTED}{}{RST}", trunc(&format!("(+{rem} more notice lines{hint})"), lw)));
    }
    rows
}

/// Extract unified diff lines for an `edit` tool call (both single-edit AND batch `edits: [...]`).
fn edit_diff_lines(input: &Value, out: &str) -> Vec<String> {
    let clean_out = sanitize_raw(out);
    if clean_out.lines().any(|l| l.starts_with("@@ ")) {
        let mut lines = Vec::new();
        let mut in_notice = false;
        for l in clean_out.lines() {
            let trimmed = l.trim();
            if is_post_edit_notice_start(l) {
                in_notice = true;
                continue;
            }
            if in_notice {
                if trimmed.is_empty() {
                    in_notice = false;
                }
                continue;
            }
            if l.starts_with("edited ") {
                continue;
            }
            lines.push(l.to_string());
        }
        while lines.last().is_some_and(|l| l.trim().is_empty()) {
            lines.pop();
        }
        if !lines.is_empty() {
            return lines;
        }
    }
    // Compute unified diff directly from input (handles both single `old_string`/`new_string` AND batch `edits: [...]`).
    let mut pairs: Vec<(&str, &str)> = Vec::new();
    if let (Some(old), Some(new)) = (input["old_string"].as_str(), input["new_string"].as_str()) {
        pairs.push((old, new));
    }
    if let Some(arr) = input["edits"].as_array() {
        for e in arr {
            if let (Some(old), Some(new)) = (e["old_string"].as_str(), e["new_string"].as_str()) {
                pairs.push((old, new));
            }
        }
    }
    let mut lines = Vec::new();
    for (idx, (old, new)) in pairs.iter().enumerate() {
        if pairs.len() > 1 && idx > 0 {
            lines.push(format!("@@ edit {} @@", idx + 1));
        }
        let diff = tools::unified_diff(old, new, 2);
        if !diff.is_empty() {
            lines.extend(diff.lines().map(str::to_string));
        } else if old != new {
            for l in old.lines() {
                lines.push(format!("-{l}"));
            }
            for l in new.lines() {
                lines.push(format!("+{l}"));
            }
        }
    }
    lines
}

#[cfg(test)]
fn tool_lines(
    name: &str,
    input: &Value,
    start: Instant,
    dur: Option<Duration>,
    tail: &str,
    done: Option<&(bool, String)>,
    w: usize,
    expand_tools: bool,
) -> Vec<String> {
    tool_lines_ex(name, input, start, dur, None, tail, done, w, expand_tools)
}

#[allow(clippy::too_many_arguments)]
fn tool_lines_ex(
    name: &str,
    input: &Value,
    start: Instant,
    dur: Option<Duration>,
    done_at: Option<Instant>,
    tail: &str,
    done: Option<&(bool, String)>,
    w: usize,
    expand_tools: bool,
) -> Vec<String> {
    let lw = w.saturating_sub(4).max(1);
    let mut body: Vec<String> = Vec::new();
    let mut pill: String = String::new();

    match done {
        None => {
            let clean_tail = sanitize_raw(tail);
            let lines: Vec<&str> = clean_tail.lines().collect();
            for l in lines.iter().skip(lines.len().saturating_sub(if expand_tools { 24 } else { 6 })) {
                body.push(format!("{PLUM_MUTED}{}{RST}", trunc(l, lw)));
            }
        }
        Some((true, out)) if name == "edit" => {
            let clean_out = sanitize_raw(out);
            let diff_lines = edit_diff_lines(input, out);
            let cap = if expand_tools { 80 } else { 14 };
            let (rows, added, removed, total) = render_diff_card_lines(&diff_lines, lw, cap, false);
            body.extend(rows);
            if added > 0 || removed > 0 {
                pill = format!("{GREEN}+{added}{RST} {RED}-{removed}{RST}");
            }
            if total > cap {
                let rem = total - cap;
                let hint = if expand_tools { "" } else { " · ctrl+e to expand" };
                body.push(format!("{PLUM_MUTED}{}{RST}", trunc(&format!("(+{rem} more lines{hint})"), lw)));
            }
            let (notices, lsp_errs) = extract_post_edit_notices(&clean_out);
            if !notices.is_empty() {
                body.extend(render_post_edit_notices(&notices, lw, expand_tools));
            }
            if lsp_errs > 0 {
                let err_pill = format!("{RED}{BOLD}{lsp_errs} err{RST}");
                pill = if pill.is_empty() { err_pill } else { format!("{pill} {PLUM_FAINT}·{RST} {err_pill}") };
            }
        }
        Some((true, out)) if name == "patch" => {
            let clean_out = sanitize_raw(out);
            if let Some(first) = clean_out
                .lines()
                .next()
                .filter(|l| !l.trim().is_empty() && !is_post_edit_notice_start(l))
            {
                body.push(format!("{PLUM_MUTED}{}{RST}", trunc(first, lw)));
            }
            let diff_raw = sanitize_raw(input["diff"].as_str().unwrap_or(""));
            let diff_lines: Vec<String> = diff_raw.lines().map(str::to_string).collect();
            let cap = if expand_tools { 80 } else { 14 };
            let (rows, added, removed, total) = render_diff_card_lines(&diff_lines, lw, cap, false);
            body.extend(rows);
            if added > 0 || removed > 0 {
                pill = format!("{GREEN}+{added}{RST} {RED}-{removed}{RST}");
            }
            if total > cap {
                let rem = total - cap;
                let hint = if expand_tools { "" } else { " · ctrl+e to expand" };
                body.push(format!("{PLUM_MUTED}{}{RST}", trunc(&format!("(+{rem} more lines{hint})"), lw)));
            }
            let (notices, lsp_errs) = extract_post_edit_notices(&clean_out);
            if !notices.is_empty() {
                body.extend(render_post_edit_notices(&notices, lw, expand_tools));
            }
            if lsp_errs > 0 {
                let err_pill = format!("{RED}{BOLD}{lsp_errs} err{RST}");
                pill = if pill.is_empty() { err_pill } else { format!("{pill} {PLUM_FAINT}·{RST} {err_pill}") };
            }
        }
        Some((true, out)) if name == "write" => {
            let clean_out = sanitize_raw(out);
            let content = sanitize_raw(input["content"].as_str().unwrap_or(""));
            let path = input["path"].as_str().unwrap_or("");
            let lang = lang_from_path(path);
            let lines: Vec<&str> = content.lines().collect();
            let n = lines.len();
            pill = format!("{GREEN}+{n} line{}{RST}", if n == 1 { "" } else { "s" });
            let cap = if expand_tools { 60 } else { 6 };
            let show_gutter = lw >= 18;
            let code_w = if show_gutter { lw - 7 } else { lw };
            for (idx, l) in lines.iter().take(cap).enumerate() {
                let cut = trunc(l, code_w);
                let hl = highlight_code_line(&cut, lang);
                if show_gutter {
                    body.push(aside(&format!("{PLUM_FAINT}{:>4} │ {RST}", idx + 1)) + &hl);
                } else {
                    body.push(hl);
                }
            }
            if n > cap {
                let rem = n - cap;
                let hint = if expand_tools { "" } else { " · ctrl+e to expand" };
                body.push(format!("{PLUM_MUTED}{}{RST}", trunc(&format!("(+{rem} more lines{hint})"), lw)));
            }
            let (notices, lsp_errs) = extract_post_edit_notices(&clean_out);
            if !notices.is_empty() {
                body.extend(render_post_edit_notices(&notices, lw, expand_tools));
            }
            if lsp_errs > 0 {
                let err_pill = format!("{RED}{BOLD}{lsp_errs} err{RST}");
                pill = format!("{pill} {PLUM_FAINT}·{RST} {err_pill}");
            }
        }
        Some((true, out)) if name == "read" => {
            let clean_out = sanitize_raw(out);
            let n = clean_out.lines().filter(|l| !l.starts_with("[lines ")).count();
            if !clean_out.starts_with('(') {
                pill = format!("{PLUM_MUTED}{n} line{}{RST}", if n == 1 { "" } else { "s" });
            }
            if clean_out.starts_with('(') {
                body.push(format!("{PLUM_MUTED}{}{RST}", trunc(clean_out.lines().next().unwrap_or(""), lw)));
            } else if expand_tools {
                let lines: Vec<&str> = clean_out.lines().collect();
                for l in lines.iter().take(80) {
                    body.push(format!("{DIM}{}{RST}", trunc(l, lw)));
                }
                if lines.len() > 80 {
                    body.push(format!(
                        "{PLUM_MUTED}{}{RST}",
                        trunc(&format!("(+{} more lines)", lines.len() - 80), lw)
                    ));
                }
            }
        }
        Some((true, _)) if name == "todo" => {
            if let Some(items) = input["items"].as_array() {
                let total = items.len();
                let done_n = items.iter().filter(|it| it["status"].as_str() == Some("done")).count();
                let pcol = if total > 0 && done_n == total { GREEN } else { PLUM_MUTED };
                pill = format!("{pcol}{done_n}/{total} done{RST}");
                let cap = if expand_tools { 50 } else { 10 };
                for it in items.iter().take(cap) {
                    let txt = sanitize_raw(it["text"].as_str().unwrap_or(""));
                    let st = it["status"].as_str().unwrap_or("pending");
                    let cut = trunc(&txt, lw.saturating_sub(2));
                    let row = match st {
                        "done" => format!("{GREEN}✓{RST} {PLUM_MUTED}{cut}{RST}"),
                        "doing" | "in_progress" => format!("{VIOLET}{BOLD}▸{RST} {LAVENDER}{BOLD}{cut}{RST}"),
                        _ => format!("{PLUM_FAINT}○{RST} {DIM}{cut}{RST}"),
                    };
                    body.push(row);
                }
                if total > cap {
                    body.push(format!("{PLUM_MUTED}(+{} more items){RST}", total - cap));
                }
            }
        }
        Some((true, out)) if name == "grep" => {
            let clean_out = sanitize_raw(out);
            let lines: Vec<&str> = clean_out.lines().filter(|l| !l.is_empty()).collect();
            let is_empty = lines.is_empty() || clean_out.starts_with('(');
            if !is_empty {
                let n = lines.len();
                pill = format!("{PLUM_MUTED}{n} match{}{RST}", if n == 1 { "" } else { "es" });
            }
            let cap = if expand_tools { 80 } else { 6 };
            for l in lines.iter().take(cap) {
                body.push(highlight_grep_line(l, lw));
            }
            if lines.len() > cap {
                let rem = lines.len() - cap;
                let hint = if expand_tools { "" } else { " · ctrl+e to expand" };
                body.push(format!("{PLUM_MUTED}{}{RST}", trunc(&format!("(+{rem} more matches{hint})"), lw)));
            }
        }
        Some((true, out)) if name == "glob" => {
            let clean_out = sanitize_raw(out);
            let lines: Vec<&str> = clean_out.lines().filter(|l| !l.is_empty()).collect();
            if !lines.is_empty() && !clean_out.starts_with('(') {
                let n = lines.len();
                pill = format!("{PLUM_MUTED}{n} file{}{RST}", if n == 1 { "" } else { "s" });
            }
            let cap = if expand_tools { 80 } else { 6 };
            for l in lines.iter().take(cap) {
                body.push(format!("{LAVENDER}{}{RST}", trunc(l, lw)));
            }
            if lines.len() > cap {
                let rem = lines.len() - cap;
                let hint = if expand_tools { "" } else { " · ctrl+e to expand" };
                body.push(format!("{PLUM_MUTED}{}{RST}", trunc(&format!("(+{rem} more files{hint})"), lw)));
            }
        }
        Some((true, out)) if name == "symbol" => {
            let clean_out = sanitize_raw(out);
            let lines: Vec<&str> = clean_out.lines().filter(|l| !l.trim().is_empty()).collect();
            let is_diag = input["action"].as_str() == Some("diagnostics")
                || clean_out.trim_start().starts_with("[lsp diagnostics");
            let mut diag_errs = 0usize;
            if is_diag {
                for l in &lines {
                    if classify_lsp_diag_line(l.trim()) == NoticeKind::LspError {
                        diag_errs += 1;
                    }
                }
            }
            if diag_errs > 0 {
                pill = format!("{RED}{BOLD}{diag_errs} err{RST}");
            } else if !lines.is_empty() && !clean_out.starts_with('(') {
                let n = lines.len();
                pill = format!("{CYAN}{n} line{}{RST}", if n == 1 { "" } else { "s" });
            }
            let cap = if expand_tools { 80 } else { 8 };
            for l in lines.iter().take(cap) {
                let trimmed = l.trim();
                let row = if is_diag && l.starts_with("[lsp diagnostics") {
                    format!("{RED}{BOLD}{}{RST}", trunc(trimmed, lw))
                } else if l.starts_with("[caller impact:") || l.starts_with("[atom: signature of") {
                    format!("{ORCHID}{BOLD}{}{RST}", trunc(trimmed, lw))
                } else if is_diag {
                    match classify_lsp_diag_line(trimmed) {
                        NoticeKind::LspError => style_lsp_diag_line(trimmed, lw, false),
                        NoticeKind::LspWarn => style_lsp_diag_line(trimmed, lw, true),
                        _ => {
                            let hl = highlight_grep_line(l, lw);
                            if hl.contains(CYAN) {
                                hl
                            } else if trimmed.starts_with('(') {
                                format!("{PLUM_MUTED}{}{RST}", trunc(l, lw))
                            } else {
                                format!("{LAVENDER}{}{RST}", trunc(l, lw))
                            }
                        }
                    }
                } else {
                    let hl = highlight_grep_line(l, lw);
                    if hl.contains(CYAN) {
                        hl
                    } else if trimmed.starts_with('(') {
                        format!("{PLUM_MUTED}{}{RST}", trunc(l, lw))
                    } else {
                        format!("{LAVENDER}{}{RST}", trunc(l, lw))
                    }
                };
                body.push(if vis(&row) > lw { trunc_styled(&row, lw) } else { row });
            }
            if lines.len() > cap {
                let rem = lines.len() - cap;
                let hint = if expand_tools { "" } else { " · ctrl+e to expand" };
                body.push(format!("{PLUM_MUTED}{}{RST}", trunc(&format!("(+{rem} more lines{hint})"), lw)));
            }
        }
        Some((true, out)) if name == "memory" => {
            let clean_out = sanitize_raw(out);
            let lines: Vec<&str> = clean_out.lines().filter(|l| !l.trim().is_empty()).collect();
            let note_count = lines
                .iter()
                .filter(|l| {
                    let t = l.trim();
                    t.starts_with("- ") || t.starts_with("* ") || t.starts_with("• ")
                })
                .count();
            if note_count > 0 {
                pill = format!("{ORCHID}{note_count} note{}{RST}", if note_count == 1 { "" } else { "s" });
            }
            let cap = if expand_tools { 60 } else { 6 };
            for l in lines.iter().take(cap) {
                let trimmed = l.trim();
                let row = if let Some(rest) = trimmed
                    .strip_prefix("- ")
                    .or_else(|| trimmed.strip_prefix("* "))
                    .or_else(|| trimmed.strip_prefix("• "))
                {
                    format!("{ORCHID}✦{RST} {LAVENDER}{}{RST}", trunc(rest, lw.saturating_sub(2)))
                } else if trimmed.starts_with('(') {
                    format!("{PLUM_MUTED}{}{RST}", trunc(trimmed, lw))
                } else {
                    format!("{LAVENDER}{}{RST}", trunc(trimmed, lw))
                };
                body.push(if vis(&row) > lw { trunc_styled(&row, lw) } else { row });
            }
            if lines.len() > cap {
                let rem = lines.len() - cap;
                let hint = if expand_tools { "" } else { " · ctrl+e to expand" };
                body.push(format!("{PLUM_MUTED}{}{RST}", trunc(&format!("(+{rem} more notes{hint})"), lw)));
            }
        }
        Some((ok, out)) => {
            let clean_out = sanitize_raw(out);
            let col = if *ok { DIM } else { RED };
            let lines: Vec<&str> = clean_out.lines().collect();
            let cap = if expand_tools { 80 } else if *ok { 5 } else { 10 };
            for l in lines.iter().take(cap) {
                body.push(format!("{col}{}{RST}", trunc(l, lw)));
            }
            if lines.len() > cap {
                let rem = lines.len() - cap;
                let hint = if expand_tools { "" } else { " · ctrl+e to expand" };
                body.push(format!("{PLUM_MUTED}{}{RST}", trunc(&format!("(+{rem} more lines{hint})"), lw)));
            }
        }
    }

    // The state in column 0, the tool's icon in column 2 and its title in column 4.
    let (icon, icon_col) = tool_badge(name);
    let title = trunc(&tool_title(name), w.saturating_sub(12).max(4));
    let dur_str = match done {
        None => format!("{}s", start.elapsed().as_secs()),
        Some(_) => dur.map(fmt_dur).unwrap_or_default(),
    };
    let meta = match (pill.is_empty(), dur_str.is_empty()) {
        (true, true) => String::new(),
        (false, true) => format!("  {pill}"),
        (true, false) => format!("  {PLUM_FAINT}{dur_str}{RST}"),
        (false, false) => format!("  {pill} {PLUM_FAINT}· {dur_str}{RST}"),
    };
    let arg = trunc(&sanitize_raw(&tool_arg(name, input)), w.saturating_sub(6 + vis(&title) + vis(&meta)));

    // A finished call cools from its glow to its resting colours.
    let cool = |rest: glow::Rgb| {
        let t = done_at.map_or(1.0, |t| t.elapsed().as_secs_f64() / TOOL_COOL.as_secs_f64());
        fg_rgb(lerp_rgb(hot(0.5), rest, ease_out_cubic(t)))
    };
    let (state, title) = match done {
        None => (spinner(start), if still() { format!("{LAVENDER}{title}") } else { shimmer_text(&title, start.elapsed().as_millis(), dim(0.15), glow::WHITE) }),
        Some((true, _)) => (format!("{}{BOLD}✓", cool((182, 203, 169))), format!("{}{title}", cool((242, 242, 242)))),
        Some((false, _)) => (format!("{}{BOLD}✗", cool((231, 165, 165))), format!("{}{title}", cool((242, 242, 242)))),
    };
    let lead = aside(&format!("{state}{RST} {icon_col}{icon}{RST} "));
    let mut v = Vec::with_capacity(body.len() + 1);
    v.push(trunc_styled(&format!("{lead}{BOLD}{title}{RST}{PLUM_MUTED}({arg}){RST}{meta}"), w));
    let last = body.len().saturating_sub(1);
    v.extend(body.into_iter().enumerate().map(|(i, b)| trunc_styled(&format!("{}{b}{RST}", rail(i == last && done.is_some())), w)));
    v
}

/// The mark of something still running.
fn spinner(start: Instant) -> String {
    let ms = start.elapsed().as_millis();
    format!("{}{}", fg_rgb(spectrum(ms as f64 / 2000.0)), spin(ms))
}

fn tool_title(name: &str) -> String {
    let mut c = name.chars();
    c.next().map(|f| f.to_ascii_uppercase().to_string() + c.as_str()).unwrap_or_default()
}

/// The call's argument summary, as shown in `Title(arg)`.
fn tool_arg(name: &str, input: &Value) -> String {
    let s = tools::summary(name, input);
    let (keys, act): (&[&str], _) = match name {
        _ if !s.is_empty() => return s,
        "symbol" => (&["query", "symbol", "path"], input["action"].as_str()),
        "memory" => (&["key", "topic", "note", "content"], input["action"].as_str()),
        _ => return s,
    };
    let target = keys.iter().find_map(|k| input[*k].as_str()).unwrap_or("");
    format!("{} {target}", act.unwrap_or("")).trim().to_string()
}

fn wait_mark(st: &CallState) -> (&'static str, &'static str) {
    match st {
        CallState::Queued(_) => ("○", PLUM_FAINT),
        CallState::Approval => ("◐", YELLOW),
        CallState::Denied => ("⊘", RED),
        CallState::Skipped | CallState::Cancelled => ("–", PLUM_FAINT),
    }
}

/// A folded call of a group: quiet when all went well, else with what is going on or went wrong.
fn member_line(name: &str, input: &Value, wait: Option<&CallState>, start: Instant, done: Option<&(bool, String)>, w: usize) -> String {
    let (mark, note) = match (wait, done) {
        (Some(st), _) => {
            let (glyph, col) = wait_mark(st);
            (format!("{col}{glyph}"), format!("{col}{}", state_text(st)))
        }
        (_, Some((true, _))) => (" ".into(), String::new()),
        (_, Some((false, out))) => (format!("{RED}{BOLD}✗"), format!("{RED}{}", sanitize_raw(out.lines().find(|l| !l.trim().is_empty()).unwrap_or("failed")))),
        _ => (spinner(start), String::new()),
    };
    // Both the call and the note get at least half of the row.
    let note_w = if note.is_empty() { 0 } else { (vis(&note) + 2).min(w / 2) };
    let call = format!("{}({})", tool_title(name), sanitize_raw(&tool_arg(name, input)).replace(['\n', '\r'], " "));
    let call = trunc(&call, w.saturating_sub(4 + note_w));
    trunc_styled(&format!("{}{PLUM_MUTED}{call}{RST}  {note}{RST}", aside(&format!("{mark}{RST} {PLUM_FAINT}↳{RST} "))), w).trim_end().to_string()
}

/// A call that is not running: queued (with why), awaiting approval, or never run.
fn wait_line(name: &str, input: &Value, st: &CallState, w: usize) -> String {
    let (glyph, col) = wait_mark(st);
    let (icon, icon_col) = tool_badge(name);
    let title = trunc(&tool_title(name), w.saturating_sub(12).max(4));
    let what = state_text(st);
    let budget = w.saturating_sub(2 + vis(icon) + 1 + vis(&title) + 2 + 2 + vis(what));
    let arg = trunc(&sanitize_raw(&tool_arg(name, input)), budget);
    let lead = aside(&format!("{col}{glyph}{RST} {icon_col}{icon}{RST} "));
    trunc_styled(&format!("{lead}{PLUM_MUTED}{title}({arg}){RST}  {col}{what}{RST}"), w)
}

/// The title of a group of calls: what they are for and how far they are. Their rows below say the rest.
fn group_line(label: &str, start: Instant, s: &GroupStats, w: usize, expanded: bool) -> String {
    let elapsed = s.end.unwrap_or_else(Instant::now).duration_since(start);
    let state = match s.end {
        None => spinner(start),
        Some(_) if s.failed + s.stopped > 0 => format!("{RED}{BOLD}✗"),
        Some(_) => format!("{GREEN}{BOLD}✓"),
    };
    let (icon, icon_col) = tool_badge(match label {
        "Explore code" => "grep",
        "Update files" => "edit",
        "Research online" => "search",
        "Run checks" | "Git operations" | "Run commands" => "bash",
        name => name,
    });
    let mut meta = vec![if s.end.is_none() { format!("{}/{} calls", s.done, s.calls) } else { format!("{} calls", s.calls) }];
    if s.end.is_none() || !s.busy.is_zero() {
        meta.push(fmt_dur(elapsed));
    }
    let overlap = s.busy.as_secs_f64() / elapsed.as_secs_f64().max(0.001);
    if s.end.is_some() && overlap >= 1.3 {
        meta.push(format!("{overlap:.1}× parallel"));
    }
    if s.failed > 0 {
        meta.push(format!("{RED}{} failed{PLUM_MUTED}", s.failed));
    }
    if s.stopped > 0 {
        meta.push(format!("{} not run", s.stopped));
    }
    if !s.kinds.is_empty() {
        meta.push(s.kinds.clone());
    }
    let hint = if expanded { "" } else { " · ctrl+e" };
    let lead = aside(&format!("{state}{RST} {icon_col}{icon}{RST} "));
    let row = format!("{lead}{BOLD}{LAVENDER}{}{RST}  {PLUM_MUTED}{}{RST}{PLUM_FAINT}{hint}{RST}", tool_title(label), meta.join(" · "));
    trunc_styled(&row, w)
}

// ---- Rich Markdown & Lightweight Built-In Syntax Highlighting ----

fn parse_fence_open(trimmed: &str) -> Option<(char, usize, &str)> {
    let first = trimmed.chars().next()?;
    if first != '`' && first != '~' {
        return None;
    }
    let count = trimmed.chars().take_while(|&c| c == first).count();
    if count < 3 {
        return None;
    }
    let rest = trimmed[count * first.len_utf8()..].trim();
    // CommonMark: backtick info strings cannot contain backticks.
    if first == '`' && rest.contains('`') {
        return None;
    }
    Some((first, count, rest))
}

fn is_hr(trimmed: &str) -> bool {
    let mut ch: Option<char> = None;
    let mut count = 0usize;
    for c in trimmed.chars() {
        if c == ' ' || c == '\t' {
            continue;
        }
        if matches!(c, '-' | '*' | '_') {
            if let Some(prev) = ch {
                if prev != c {
                    return false;
                }
            } else {
                ch = Some(c);
            }
            count += 1;
        } else {
            return false;
        }
    }
    count >= 3
}

#[derive(Clone, Copy)]
enum Align {
    Left,
    Center,
    Right,
}

fn split_table_cells(line: &str) -> Vec<&str> {
    let t = line.trim();
    let t = t.strip_prefix('|').unwrap_or(t);
    let t = t.strip_suffix('|').unwrap_or(t);
    t.split('|').map(str::trim).collect()
}

fn parse_table_sep(line: &str) -> Option<Vec<Align>> {
    if !line.contains('|') {
        return None;
    }
    let cells = split_table_cells(line);
    if cells.is_empty() {
        return None;
    }
    let mut aligns = Vec::with_capacity(cells.len());
    for c in cells {
        if c.is_empty() {
            return None;
        }
        let left = c.starts_with(':');
        let right = c.ends_with(':');
        let mid = c.trim_start_matches(':').trim_end_matches(':');
        if mid.is_empty() || !mid.chars().all(|ch| ch == '-') {
            return None;
        }
        aligns.push(match (left, right) {
            (true, true) => Align::Center,
            (false, true) => Align::Right,
            _ => Align::Left,
        });
    }
    Some(aligns)
}

fn align_cell(styled: &str, col_w: usize, align: Align) -> String {
    let vw = vis(styled);
    if vw >= col_w {
        return trunc_styled(styled, col_w);
    }
    let pad = col_w - vw;
    match align {
        Align::Left => format!("{styled}{}", " ".repeat(pad)),
        Align::Right => format!("{}{styled}", " ".repeat(pad)),
        Align::Center => {
            let l = pad / 2;
            let r = pad - l;
            format!("{}{styled}{}", " ".repeat(l), " ".repeat(r))
        }
    }
}

/// One of a prompt's answers: what it does, then its keys in a quieter colour.
fn choice_row(idx: usize, label: &str, picked: bool, danger: bool, w: usize) -> String {
    let label = trunc(label, w.saturating_sub(2));
    let (what, keys) = label.split_once("  ").map_or((label.as_str(), String::new()), |(a, b)| (a, format!("  {PLUM_MUTED}{b}")));
    let col = if danger { RED } else if picked { LAVENDER } else { PLUM_MUTED };
    let (lead, bold) = if picked { (format!("{ACCENT}{BOLD}❯{RST} "), BOLD) } else { ("  ".into(), "") };
    touch(Hit::Choice(idx), &glow::bar(if picked { BG_SELECT } else { "" }, &format!("{lead}{col}{bold}{what}{RST}{keys}{RST}"), w))
}

/// An answer the model suggests, whole: numbered, its rows under each other, what explains it quieter.
fn option_rows(idx: usize, count: usize, option: &str, picked: bool, w: usize) -> Vec<String> {
    let digits = count.to_string().len();
    let left = digits + 4;
    let (lit, bg) = if picked { (format!("{LAVENDER}{BOLD}"), BG_SELECT) } else { (String::new(), "") };
    let clean = reveal(option);
    let mut rows = vec![];
    for line in clean.lines().filter(|l| !l.trim().is_empty()) {
        let ends = [": ", " — ", " – ", " - "].iter().filter_map(|sep| line.find(sep)).filter(|at| *at > 0).min();
        let (label, rest) = if rows.is_empty() { line.split_at(ends.unwrap_or(line.len())) } else { ("", line) };
        rows.extend(wrap(&format!("{lit}{label}{RST}{PLUM_MUTED}{rest}{RST}"), w.saturating_sub(left).max(1)));
    }
    let mark = if picked { format!("{ACCENT}{BOLD}❯{RST} ") } else { "  ".into() };
    let number = format!("{mark}{lit}{:>digits$}.{RST} ", idx + 1);
    let row = |(i, row): (usize, String)| {
        let lead = if i == 0 { number.clone() } else { " ".repeat(left) };
        touch(Hit::Answer(idx), &glow::bar(bg, &(lead + &row), w))
    };
    rows.into_iter().enumerate().map(row).collect()
}

/// Truncate an already-ANSI-styled string cleanly to `max_w` display columns, closing with `RST`.
fn trunc_styled(s: &str, max_w: usize) -> String {
    if max_w == 0 {
        return String::new();
    }
    if vis(s) <= max_w {
        return s.to_string();
    }
    if max_w == 1 {
        return format!("…{RST}");
    }
    let mut out = String::new();
    let mut n = 0usize;
    let mut in_osc8 = false;
    let mut open = 0usize;
    let bytes = s.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == 0x1b {
            let end = ansi_seq_len(bytes, i);
            let seq = &s[i..i + end];
            if seq.starts_with("\x1b]8;") {
                let inner = seq
                    .strip_prefix("\x1b]8;")
                    .unwrap_or("")
                    .trim_end_matches('\x07')
                    .trim_end_matches("\x1b\\");
                let url = inner.split_once(';').map_or("", |(_, u)| u);
                in_osc8 = !url.is_empty();
            } else if seq == END {
                open = open.saturating_sub(1);
            } else if seq.ends_with('z') {
                open += 1;
            }
            out.push_str(seq);
            i += end;
            continue;
        }
        let ch = s[i..].chars().next().unwrap();
        let w = cw(ch);
        if n + w + 1 > max_w {
            break;
        }
        out.push(ch);
        n += w;
        i += ch.len_utf8();
    }
    out.push('…');
    if in_osc8 {
        out.push_str("\x1b]8;;\x1b\\");
    }
    out.push_str(RST);
    out.push_str(&END.repeat(open));
    out
}

fn render_table(rows: &[Vec<&str>], aligns: &[Align], tw: usize) -> Vec<String> {
    let ncols = aligns.len().max(rows.iter().map(Vec::len).max().unwrap_or(0));
    if ncols == 0 {
        return vec![];
    }
    let styled_rows: Vec<Vec<String>> = rows
        .iter()
        .map(|r| {
            (0..ncols)
                .map(|c| md_inline(r.get(c).copied().unwrap_or("")))
                .collect()
        })
        .collect();
    let mut widths: Vec<usize> = vec![3; ncols];
    for r in &styled_rows {
        for (c, cell) in r.iter().enumerate() {
            widths[c] = widths[c].max(vis(cell));
        }
    }
    // Fit table cleanly within `tw`: `│ ` + cells + ` │ ` separators + ` │` = 3*ncols + 1 overhead.
    let overhead = 3 * ncols + 1;
    let avail = tw.saturating_sub(overhead);
    // Shrink the widest column first; cells wrap below instead of losing text.
    while widths.iter().sum::<usize>() > avail {
        let Some((idx, &wmax)) = widths.iter().enumerate().max_by_key(|&(_, &w)| w) else { break };
        if wmax <= 1 {
            break;
        }
        widths[idx] -= 1;
    }

    let hbar = |l: char, m: char, r: char| -> String {
        let segs: Vec<String> = widths.iter().map(|&w| "─".repeat(w + 2)).collect();
        let s = format!("{PLUM_MUTED}{l}{}{r}{RST}", segs.join(&m.to_string()));
        if vis(&s) > tw { trunc_styled(&s, tw) } else { s }
    };
    let mut out = Vec::with_capacity(styled_rows.len() + 3);
    out.push(hbar('╭', '┬', '╮'));
    for (ri, r) in styled_rows.iter().enumerate() {
        let cells: Vec<Vec<String>> = r
            .iter()
            .enumerate()
            .map(|(ci, cell)| if vis(cell) <= widths[ci] { vec![cell.clone()] } else { wrap(cell, widths[ci]) })
            .collect();
        let height = cells.iter().map(Vec::len).max().unwrap_or(1);
        for k in 0..height {
            let mut line = format!("{PLUM_MUTED}│{RST}");
            for (ci, parts) in cells.iter().enumerate() {
                let al = aligns.get(ci).copied().unwrap_or(Align::Left);
                let part = parts.get(k).map_or("", |p| p.trim_end_matches(' '));
                let aligned = align_cell(part, widths[ci], al);
                if ri == 0 {
                    line.push_str(&format!(" {BOLD}{LAVENDER}{aligned}{RST} {PLUM_MUTED}│{RST}"));
                } else {
                    line.push_str(&format!(" {aligned}{RST} {PLUM_MUTED}│{RST}"));
                }
            }
            out.push(if vis(&line) > tw { trunc_styled(&line, tw) } else { line });
        }
        if ri == 0 {
            out.push(hbar('├', '┼', '┤'));
        }
    }
    out.push(hbar('╰', '┴', '╯'));
    out
}

/// Block-level rich Markdown renderer: tables, syntax-highlighted fenced code blocks,
/// heading hierarchy, blockquotes, horizontal rules, task lists, ordered/unordered lists, and inline styles.
fn render_md(text: &str, tw: usize) -> Vec<String> {
    let lines: Vec<&str> = text.split('\n').collect();
    render_md_lines(&lines, tw)
}

fn render_md_lines(lines: &[&str], tw: usize) -> Vec<String> {
    let tw = tw.max(1);
    let mut out = Vec::new();
    let mut i = 0usize;
    let mut fence: Option<(char, usize, String)> = None;

    while i < lines.len() {
        let line = lines[i];
        let trimmed = line.trim_start();

        // Inside fenced code block.
        if let Some((fc, fl, ref lang)) = fence {
            let run = trimmed.chars().take_while(|&c| c == fc).count();
            if run >= fl && trimmed[run * fc.len_utf8()..].trim().is_empty() {
                out.push(aside(&format!("{PLUM_FAINT}╰───{RST}")));
                fence = None;
            } else {
                let code_w = tw.saturating_sub(2).max(1);
                let hl = highlight_code_line(line, lang);
                let gutter = aside(&format!("{PLUM_FAINT}│{RST} "));
                for r in wrap(&hl, code_w) {
                    out.push(format!("{gutter}{r}"));
                }
            }
            i += 1;
            continue;
        }

        // Opening code fence (```, ````, ~~~).
        if let Some((fc, fl, info)) = parse_fence_open(trimmed) {
            let lang = info.split_whitespace().next().unwrap_or("").to_string();
            if lang.is_empty() {
                out.push(aside(&format!("{PLUM_FAINT}╭───{RST}")));
            } else {
                let lbl = trunc(&lang, tw.saturating_sub(4));
                let rem = tw.saturating_sub(4 + vis(&lbl)).min(16);
                let tail_rule = if rem >= 2 {
                    format!(" {PLUM_FAINT}{}{RST}", "─".repeat(rem - 1))
                } else {
                    String::new()
                };
                out.push(aside(&format!("{PLUM_FAINT}╭─{RST} {CYAN}{lbl}{RST}{tail_rule}")));
            }
            fence = Some((fc, fl, lang));
            i += 1;
            continue;
        }

        // Markdown table (header + separator row + body rows).
        if line.contains('|') && i + 1 < lines.len() {
            if let Some(aligns) = parse_table_sep(lines[i + 1]) {
                let mut trows: Vec<Vec<&str>> = vec![split_table_cells(line)];
                i += 2;
                while i < lines.len() {
                    let rl = lines[i];
                    if rl.trim().is_empty() || !rl.contains('|') || parse_fence_open(rl.trim_start()).is_some() {
                        break;
                    }
                    trows.push(split_table_cells(rl));
                    i += 1;
                }
                out.extend(render_table(&trows, &aligns, tw));
                continue;
            }
        }

        // Horizontal rule.
        if is_hr(trimmed) {
            let w_hr = tw.min(48).max(4);
            out.push(gradient_rule(w_hr));
            i += 1;
            continue;
        }

        // Heading hierarchy with inline markdown support.
        if let Some((level, rest)) = parse_heading(trimmed) {
            let styled = match level {
                1 => format!("{BOLD}{UNDER}{ACCENT}{}{RST}", md_inline_with_base(rest, &format!("{BOLD}{UNDER}{ACCENT}"))),
                2 => format!("{BOLD}{CYAN}{}{RST}", md_inline_with_base(rest, &format!("{BOLD}{CYAN}"))),
                _ => format!("{BOLD}{ORCHID}{}{RST}", md_inline_with_base(rest, &format!("{BOLD}{ORCHID}"))),
            };
            out.extend(wrap(&styled, tw));
            i += 1;
            continue;
        }

        // Blockquotes.
        if let Some(q) = trimmed.strip_prefix("> ").or_else(|| (trimmed == ">").then_some("")) {
            let styled = format!("{PLUM_MUTED}{}{RST}", md_inline_with_base(q, PLUM_MUTED));
            for r in wrap(&styled, tw.saturating_sub(2).max(1)) {
                out.push(aside(&format!("{ACCENT}│{RST} ")) + &r);
            }
            i += 1;
            continue;
        }

        // Normal paragraph / list line.
        let rendered = md_list_or_para(line);
        out.extend(wrap(&rendered, tw));
        i += 1;
    }

    out
}

fn parse_heading(trimmed: &str) -> Option<(usize, &str)> {
    let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
    if (1..=6).contains(&hashes) {
        let rest = &trimmed[hashes..];
        if rest.starts_with(' ') {
            return Some((hashes, rest.trim_start()));
        }
    }
    None
}

fn parse_ordered_list(trimmed: &str) -> Option<(&str, &str)> {
    let digits = trimmed.bytes().take_while(|b| b.is_ascii_digit()).count();
    if digits == 0 || digits > 4 {
        return None;
    }
    let after = &trimmed[digits..];
    let rest = after.strip_prefix(". ")?;
    Some((&trimmed[..digits], rest))
}

fn md_list_or_para(line: &str) -> String {
    let t = line.trim_start();
    let indent = &line[..line.len() - t.len()];
    if let Some(rest) = t.strip_prefix("- [x] ").or_else(|| t.strip_prefix("- [X] ")).or_else(|| t.strip_prefix("* [x] ")).or_else(|| t.strip_prefix("* [X] ")) {
        return format!("{indent}{GREEN}✓{RST} {}", md_inline(rest));
    }
    if let Some(rest) = t.strip_prefix("- [ ] ").or_else(|| t.strip_prefix("* [ ] ")) {
        return format!("{indent}{PLUM_MUTED}○{RST} {}", md_inline(rest));
    }
    if let Some(rest) = t.strip_prefix("- ").or_else(|| t.strip_prefix("* ")) {
        return format!("{indent}• {}", md_inline(rest));
    }
    if let Some((num, rest)) = parse_ordered_list(t) {
        return format!("{indent}{ACCENT}{num}.{RST} {}", md_inline(rest));
    }
    format!("{indent}{}", md_inline(t))
}

/// Line-based markdown helper (preserved for direct line rendering and unit tests).
#[allow(dead_code)]
fn md(line: &str, code: &mut bool) -> String {
    let t = line.trim_start();
    if parse_fence_open(t).is_some() {
        *code = !*code;
        return format!("{DIM}{line}{RST}");
    }
    if *code {
        return line.to_string();
    }
    if is_hr(t) {
        return format!("{DIM}────────────{RST}");
    }
    if let Some((level, rest)) = parse_heading(t) {
        return match level {
            1 => format!("{BOLD}{UNDER}{ACCENT}{}{RST}", md_inline_with_base(rest, &format!("{BOLD}{UNDER}{ACCENT}"))),
            _ => format!("{BOLD}{}{RST}", md_inline_with_base(rest, BOLD)),
        };
    }
    if let Some(q) = t.strip_prefix("> ").or_else(|| (t == ">").then_some("")) {
        return format!("{ACCENT}│{RST} {DIM}{}{RST}", md_inline_with_base(q, DIM));
    }
    md_list_or_para(line)
}

fn md_inline(s: &str) -> String {
    md_inline_with_base(s, "")
}

/// Parse inline markdown: `` `code` ``, `[label](url)` (OSC 8), `***bold italic***`,
/// `**bold**`, `*italic*`, and `~~strikethrough~~`.
fn md_inline_with_base(s: &str, base: &str) -> String {
    let bytes = s.as_bytes();
    let n = bytes.len();
    let mut o = String::with_capacity(n + 16);
    let mut i = 0usize;

    while i < n {
        // Inline code `...`
        if bytes[i] == b'`' {
            if let Some(rel) = s[i + 1..].find('`') {
                let code_txt = &s[i + 1..i + 1 + rel];
                o.push_str(CYAN);
                o.push_str(code_txt);
                o.push_str("\x1b[39m");
                if !base.is_empty() {
                    o.push_str(base);
                }
                i += rel + 2;
                continue;
            }
        }

        // Markdown link [label](url)
        if bytes[i] == b'[' {
            if let Some((label, url, total_len)) = parse_md_link(&s[i..]) {
                // A label that names an address must not hide a different one.
                let label = if label.contains("://") { url } else { label };
                // Other schemes would let a reply start whatever program is registered for them.
                let web = ["https://", "http://", "mailto:"].iter().any(|p| url.get(..p.len()).is_some_and(|u| u.eq_ignore_ascii_case(p)));
                let (open, close) = if web { (format!("\x1b]8;;{url}\x1b\\"), "\x1b]8;;\x1b\\") } else { (String::new(), "") };
                o.push_str(&format!("{open}{UNDER}{CYAN}{label}\x1b[24m\x1b[39m{close}"));
                if !base.is_empty() {
                    o.push_str(base);
                }
                i += total_len;
                continue;
            }
        }

        // Bold + Italic ***...***
        if s[i..].starts_with("***") {
            if let Some(rel) = s[i + 3..].find("***").filter(|&r| r > 0) {
                let inner = &s[i + 3..i + 3 + rel];
                o.push_str("\x1b[1m\x1b[3m");
                o.push_str(&md_inline_with_base(inner, "\x1b[1m\x1b[3m"));
                o.push_str("\x1b[23m\x1b[22m");
                if !base.is_empty() {
                    o.push_str(base);
                }
                i += rel + 6;
                continue;
            }
        }

        // Bold **...**
        if s[i..].starts_with("**") {
            if let Some(rel) = s[i + 2..].find("**").filter(|&r| r > 0) {
                let inner = &s[i + 2..i + 2 + rel];
                o.push_str("\x1b[1m");
                o.push_str(&md_inline_with_base(inner, "\x1b[1m"));
                o.push_str("\x1b[22m");
                if !base.is_empty() {
                    o.push_str(base);
                }
                i += rel + 4;
                continue;
            }
        }

        // Strikethrough ~~...~~
        if s[i..].starts_with("~~") {
            if let Some(rel) = s[i + 2..].find("~~").filter(|&r| r > 0) {
                let inner = &s[i + 2..i + 2 + rel];
                o.push_str(STRIKE);
                o.push_str(&md_inline_with_base(inner, STRIKE));
                o.push_str("\x1b[29m");
                if !base.is_empty() {
                    o.push_str(base);
                }
                i += rel + 4;
                continue;
            }
        }

        // Italic *...* (must not immediately follow/precede whitespace, and not start of **).
        if bytes[i] == b'*' && !s[i..].starts_with("**") {
            if let Some(next_ch) = s[i + 1..].chars().next().filter(|c| !c.is_whitespace()) {
                let _ = next_ch;
                if let Some(rel) = find_closing_single_star(&s[i + 1..]) {
                    let inner = &s[i + 1..i + 1 + rel];
                    o.push_str(ITALIC);
                    o.push_str(&md_inline_with_base(inner, ITALIC));
                    o.push_str("\x1b[23m");
                    if !base.is_empty() {
                        o.push_str(base);
                    }
                    i += rel + 2;
                    continue;
                }
            }
        }

        let ch = s[i..].chars().next().unwrap();
        o.push(ch);
        i += ch.len_utf8();
    }
    o
}

fn find_closing_single_star(s: &str) -> Option<usize> {
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'`' {
            if let Some(rel) = s[i + 1..].find('`') {
                i += rel + 2;
                continue;
            }
        }
        if b[i] == b'*' {
            if i + 1 < b.len() && b[i + 1] == b'*' {
                i += 2;
                continue;
            }
            if i > 0 && !b[i - 1].is_ascii_whitespace() {
                return Some(i);
            }
        }
        i += 1;
    }
    None
}

fn parse_md_link(s: &str) -> Option<(&str, &str, usize)> {
    let rest = s.strip_prefix('[')?;
    let close_b = rest.find(']')?;
    let label = &rest[..close_b];
    if label.is_empty() || label.contains('[') || label.contains('\n') {
        return None;
    }
    let after_b = rest.get(close_b + 1..)?;
    let url_rest = after_b.strip_prefix('(')?;
    let close_p = url_rest.find(')')?;
    let url = &url_rest[..close_p];
    if url.is_empty() || url.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return None;
    }
    Some((label, url, 1 + close_b + 1 + 1 + close_p + 1))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Lang {
    Rust,
    Python,
    JsTs,
    Go,
    Cpp,
    Shell,
    Json,
    TomlYaml,
    Sql,
    Diff,
    Plain,
}

fn normalize_lang(tag: &str) -> Lang {
    match tag.trim().to_ascii_lowercase().as_str() {
        "rust" | "rs" => Lang::Rust,
        "python" | "py" => Lang::Python,
        "js" | "javascript" | "ts" | "typescript" | "tsx" | "jsx" | "mjs" | "cjs" => Lang::JsTs,
        "go" | "golang" => Lang::Go,
        "c" | "cpp" | "c++" | "cc" | "cxx" | "h" | "hpp" | "hh" => Lang::Cpp,
        "sh" | "bash" | "zsh" | "shell" | "fish" => Lang::Shell,
        "json" | "jsonc" => Lang::Json,
        "toml" | "yaml" | "yml" => Lang::TomlYaml,
        "sql" => Lang::Sql,
        "diff" | "patch" => Lang::Diff,
        _ => Lang::Plain,
    }
}

fn lang_from_path(path: &str) -> &str {
    path.rsplit_once('.').map_or("", |(_, ext)| ext)
}

fn is_keyword(lang: Lang, word: &str) -> bool {
    match lang {
        Lang::Rust => matches!(
            word,
            "fn" | "let" | "mut" | "pub" | "struct" | "enum" | "impl" | "trait" | "for" | "in" | "while" | "loop"
                | "if" | "else" | "match" | "return" | "use" | "mod" | "crate" | "where" | "async" | "await" | "move"
                | "ref" | "type" | "const" | "static" | "unsafe" | "extern" | "as" | "break" | "continue" | "dyn"
        ),
        Lang::Python => matches!(
            word,
            "def" | "class" | "import" | "from" | "as" | "if" | "elif" | "else" | "for" | "in" | "while" | "return"
                | "yield" | "with" | "try" | "except" | "finally" | "raise" | "pass" | "break" | "continue" | "and"
                | "or" | "not" | "is" | "lambda" | "async" | "await" | "global" | "nonlocal" | "assert" | "del" | "match" | "case"
        ),
        Lang::JsTs => matches!(
            word,
            "function" | "const" | "let" | "var" | "return" | "if" | "else" | "for" | "of" | "in" | "while" | "do"
                | "switch" | "case" | "default" | "break" | "continue" | "class" | "extends" | "implements" | "interface"
                | "type" | "enum" | "import" | "export" | "from" | "as" | "new" | "async" | "await" | "try" | "catch"
                | "finally" | "throw" | "typeof" | "instanceof" | "readonly" | "public" | "private" | "protected"
        ),
        Lang::Go => matches!(
            word,
            "func" | "package" | "import" | "var" | "const" | "type" | "struct" | "interface" | "map" | "chan"
                | "if" | "else" | "for" | "range" | "switch" | "case" | "default" | "select" | "return" | "go"
                | "defer" | "break" | "continue" | "fallthrough" | "goto"
        ),
        Lang::Cpp => matches!(
            word,
            "int" | "long" | "short" | "unsigned" | "signed" | "char" | "float" | "double" | "void" | "bool"
                | "auto" | "const" | "static" | "extern" | "struct" | "class" | "enum" | "union" | "typedef"
                | "using" | "namespace" | "template" | "typename" | "virtual" | "override" | "final" | "public"
                | "private" | "protected" | "if" | "else" | "for" | "while" | "do" | "switch" | "case" | "default"
                | "return" | "break" | "continue" | "new" | "delete" | "sizeof" | "nullptr" | "constexpr" | "inline"
        ),
        Lang::Shell => matches!(
            word,
            "if" | "then" | "else" | "elif" | "fi" | "for" | "in" | "do" | "done" | "while" | "until" | "case"
                | "esac" | "function" | "return" | "exit" | "local" | "export" | "readonly" | "unset" | "set"
                | "shift" | "echo" | "printf" | "cd" | "test"
        ),
        Lang::Sql => {
            let up = word.to_ascii_uppercase();
            matches!(
                up.as_str(),
                "SELECT" | "FROM" | "WHERE" | "INSERT" | "INTO" | "VALUES" | "UPDATE" | "SET" | "DELETE" | "CREATE"
                    | "TABLE" | "INDEX" | "DROP" | "ALTER" | "JOIN" | "LEFT" | "RIGHT" | "INNER" | "OUTER" | "ON"
                    | "AS" | "AND" | "OR" | "NOT" | "IN" | "IS" | "GROUP" | "BY" | "ORDER" | "HAVING" | "LIMIT"
                    | "OFFSET" | "DISTINCT" | "UNION" | "CASE" | "WHEN" | "THEN" | "ELSE" | "END" | "PRIMARY" | "KEY"
            )
        }
        _ => false,
    }
}

fn is_const_word(word: &str) -> bool {
    matches!(
        word,
        "true" | "false" | "null" | "nil" | "None" | "True" | "False" | "Some" | "Ok" | "Err" | "Self" | "self"
            | "this" | "super" | "NaN" | "Infinity" | "undefined" | "NULL" | "TRUE" | "FALSE"
    )
}

fn is_type_word(lang: Lang, word: &str) -> bool {
    if matches!(
        word,
        "usize" | "isize" | "u8" | "u16" | "u32" | "u64" | "u128" | "i8" | "i16" | "i32" | "i64" | "i128"
            | "f32" | "f64" | "bool" | "str" | "char" | "size_t" | "uint8_t" | "uint32_t" | "uint64_t"
            | "int32_t" | "int64_t" | "string" | "number" | "boolean" | "any" | "unknown" | "never" | "error"
    ) {
        return true;
    }
    if matches!(lang, Lang::Rust | Lang::Python | Lang::JsTs | Lang::Go | Lang::Cpp) {
        let mut chars = word.chars();
        if let Some(first) = chars.next() {
            if first.is_ascii_uppercase() && chars.any(|c| c.is_ascii_lowercase()) {
                return true;
            }
        }
    }
    false
}

/// Fast zero-dependency single-line syntax highlighter for fenced code blocks & file previews.
fn highlight_code_line(line: &str, lang_tag: &str) -> String {
    let lang = normalize_lang(lang_tag);
    if lang == Lang::Plain {
        return line.to_string();
    }
    if lang == Lang::Diff {
        return colorize_diff_line(line, usize::MAX / 2);
    }

    let bytes = line.as_bytes();
    let n = bytes.len();

    if lang == Lang::Json {
        return highlight_json_line(line);
    }
    if lang == Lang::TomlYaml {
        return highlight_toml_yaml_line(line);
    }

    // Rust attribute / C preprocessor / Python decorator full-line/leading token check.
    let trimmed = line.trim_start();
    let indent_len = n - trimmed.len();
    if (lang == Lang::Rust && (trimmed.starts_with("#[") || trimmed.starts_with("#![")))
        || (lang == Lang::Cpp && trimmed.starts_with('#'))
        || (lang == Lang::Python && trimmed.starts_with('@'))
    {
        return format!("{}{CYAN}{trimmed}{RST}", &line[..indent_len]);
    }

    let mut out = String::with_capacity(n + 32);
    let mut i = 0usize;
    while i < n {
        // Line comments.
        let is_comment = match lang {
            Lang::Rust | Lang::JsTs | Lang::Go | Lang::Cpp => line[i..].starts_with("//"),
            Lang::Python | Lang::Shell => bytes[i] == b'#',
            Lang::Sql => line[i..].starts_with("--"),
            _ => false,
        };
        if is_comment {
            out.push_str(PLUM_MUTED);
            out.push_str(ITALIC);
            out.push_str(&line[i..]);
            out.push_str(RST);
            break;
        }
        // Inline block comment /* ... */
        if matches!(lang, Lang::Rust | Lang::JsTs | Lang::Go | Lang::Cpp | Lang::Sql) && line[i..].starts_with("/*") {
            let end = line[i + 2..].find("*/").map_or(n, |r| i + 2 + r + 2);
            out.push_str(PLUM_MUTED);
            out.push_str(ITALIC);
            out.push_str(&line[i..end]);
            out.push_str(RST);
            i = end;
            continue;
        }

        // String literals.
        let b = bytes[i];
        if b == b'"' || (b == b'`' && matches!(lang, Lang::JsTs | Lang::Go | Lang::Shell)) {
            let quote = b;
            let start = i;
            i += 1;
            while i < n {
                if bytes[i] == b'\\' && i + 1 < n {
                    i += 2;
                    continue;
                }
                if bytes[i] == quote {
                    i += 1;
                    break;
                }
                i += 1;
            }
            out.push_str(GREEN);
            out.push_str(&line[start..i]);
            out.push_str(RST);
            continue;
        }
        if b == b'\'' {
            // Rust lifetime `'a` / `'static` vs char/string literal.
            if lang == Lang::Rust {
                let mut j = i + 1;
                while j < n && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_') {
                    j += 1;
                }
                if j > i + 1 && (j >= n || bytes[j] != b'\'') {
                    out.push_str(CYAN);
                    out.push_str(&line[i..j]);
                    out.push_str(RST);
                    i = j;
                    continue;
                }
            }
            let start = i;
            i += 1;
            while i < n {
                if bytes[i] == b'\\' && i + 1 < n {
                    i += 2;
                    continue;
                }
                if bytes[i] == b'\'' {
                    i += 1;
                    break;
                }
                i += 1;
            }
            out.push_str(GREEN);
            out.push_str(&line[start..i]);
            out.push_str(RST);
            continue;
        }

        // Shell variable `$FOO` / `${FOO}`
        if lang == Lang::Shell && b == b'$' {
            let start = i;
            i += 1;
            if i < n && bytes[i] == b'{' {
                while i < n && bytes[i] != b'}' {
                    i += 1;
                }
                if i < n {
                    i += 1;
                }
            } else {
                while i < n && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                    i += 1;
                }
            }
            out.push_str(CYAN);
            out.push_str(&line[start..i]);
            out.push_str(RST);
            continue;
        }

        // Numbers.
        if b.is_ascii_digit() && (i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_')) {
            let start = i;
            i += 1;
            while i < n && (bytes[i].is_ascii_alphanumeric() || matches!(bytes[i], b'_' | b'.')) {
                i += 1;
            }
            out.push_str(YELLOW);
            out.push_str(&line[start..i]);
            out.push_str(RST);
            continue;
        }

        // Identifiers / keywords / macros / types / constants.
        if b.is_ascii_alphabetic() || b == b'_' {
            let start = i;
            i += 1;
            while i < n && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            let word = &line[start..i];
            if lang == Lang::Rust && i < n && bytes[i] == b'!' {
                i += 1;
                out.push_str(CYAN);
                out.push_str(&line[start..i]);
                out.push_str(RST);
            } else if is_keyword(lang, word) {
                out.push_str(MAGENTA);
                out.push_str(word);
                out.push_str(RST);
            } else if is_const_word(word) {
                out.push_str(YELLOW);
                out.push_str(word);
                out.push_str(RST);
            } else if is_type_word(lang, word) {
                out.push_str(CYAN);
                out.push_str(word);
                out.push_str(RST);
            } else {
                out.push_str(word);
            }
            continue;
        }

        let ch = line[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn highlight_json_line(line: &str) -> String {
    let bytes = line.as_bytes();
    let n = bytes.len();
    let mut out = String::with_capacity(n + 24);
    let mut i = 0;
    while i < n {
        if bytes[i] == b'"' {
            let start = i;
            i += 1;
            while i < n {
                if bytes[i] == b'\\' && i + 1 < n {
                    i += 2;
                    continue;
                }
                if bytes[i] == b'"' {
                    i += 1;
                    break;
                }
                i += 1;
            }
            let after = line[i..].trim_start();
            let col = if after.starts_with(':') { CYAN } else { GREEN };
            out.push_str(col);
            out.push_str(&line[start..i]);
            out.push_str(RST);
        } else if bytes[i].is_ascii_digit() || (bytes[i] == b'-' && i + 1 < n && bytes[i + 1].is_ascii_digit()) {
            let start = i;
            i += 1;
            while i < n && (bytes[i].is_ascii_alphanumeric() || matches!(bytes[i], b'.' | b'+' | b'-')) {
                i += 1;
            }
            out.push_str(YELLOW);
            out.push_str(&line[start..i]);
            out.push_str(RST);
        } else if line[i..].starts_with("true") || line[i..].starts_with("null") {
            out.push_str(MAGENTA);
            out.push_str(&line[i..i + 4]);
            out.push_str(RST);
            i += 4;
        } else if line[i..].starts_with("false") {
            out.push_str(MAGENTA);
            out.push_str("false");
            out.push_str(RST);
            i += 5;
        } else {
            let ch = line[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

fn highlight_toml_yaml_line(line: &str) -> String {
    let trimmed = line.trim_start();
    let indent = &line[..line.len() - trimmed.len()];
    if trimmed.starts_with('#') {
        return format!("{indent}{PLUM_MUTED}{ITALIC}{trimmed}{RST}");
    }
    if trimmed.starts_with('[') && trimmed.ends_with(']') {
        return format!("{indent}{BOLD}{CYAN}{trimmed}{RST}");
    }
    // Split key before `=` or `:` (when not inside quotes).
    let sep = trimmed.find('=').or_else(|| {
        trimmed.find(':').filter(|&p| trimmed[p + 1..].is_empty() || trimmed[p + 1..].starts_with(' '))
    });
    if let Some(p) = sep {
        let key = &trimmed[..p];
        let sep_ch = &trimmed[p..p + 1];
        let val = &trimmed[p + 1..];
        let hl_val = highlight_toml_val(val);
        return format!("{indent}{CYAN}{key}{RST}{sep_ch}{hl_val}");
    }
    line.to_string()
}

fn highlight_toml_val(val: &str) -> String {
    let bytes = val.as_bytes();
    let n = bytes.len();
    let mut out = String::with_capacity(n + 16);
    let mut i = 0;
    while i < n {
        if bytes[i] == b'#' {
            out.push_str(PLUM_MUTED);
            out.push_str(ITALIC);
            out.push_str(&val[i..]);
            out.push_str(RST);
            break;
        }
        if bytes[i] == b'"' || bytes[i] == b'\'' {
            let q = bytes[i];
            let start = i;
            i += 1;
            while i < n {
                if bytes[i] == b'\\' && q == b'"' && i + 1 < n {
                    i += 2;
                    continue;
                }
                if bytes[i] == q {
                    i += 1;
                    break;
                }
                i += 1;
            }
            out.push_str(GREEN);
            out.push_str(&val[start..i]);
            out.push_str(RST);
            continue;
        }
        if bytes[i].is_ascii_digit() && (i == 0 || !bytes[i - 1].is_ascii_alphanumeric()) {
            let start = i;
            i += 1;
            while i < n && (bytes[i].is_ascii_alphanumeric() || matches!(bytes[i], b'.' | b'_')) {
                i += 1;
            }
            out.push_str(YELLOW);
            out.push_str(&val[start..i]);
            out.push_str(RST);
            continue;
        }
        if bytes[i].is_ascii_alphabetic() {
            let start = i;
            while i < n && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            let w = &val[start..i];
            if matches!(w, "true" | "false" | "null" | "yes" | "no") {
                out.push_str(YELLOW);
                out.push_str(w);
                out.push_str(RST);
            } else {
                out.push_str(w);
            }
            continue;
        }
        let ch = val[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

// ---- Sanitization, ANSI Parsing, Width, Wrapping & Fuzzy Matching ----

/// Length in bytes of an ANSI escape sequence starting at `bytes[start] == 0x1b`.
fn ansi_seq_len(bytes: &[u8], start: usize) -> usize {
    let n = bytes.len();
    if start + 1 >= n {
        return 1;
    }
    match bytes[start + 1] {
        // CSI: ESC [ params intermediates final(0x40..=0x7e)
        b'[' => {
            let mut i = start + 2;
            while i < n {
                let b = bytes[i];
                i += 1;
                if (0x40..=0x7e).contains(&b) {
                    break;
                }
            }
            i - start
        }
        // OSC / DCS / APC / PM / SOS: terminated by BEL (0x07) or ST (ESC \)
        b']' | b'P' | b'_' | b'^' | b'X' => {
            let mut i = start + 2;
            while i < n {
                if bytes[i] == 0x07 {
                    i += 1;
                    break;
                }
                if bytes[i] == 0x1b && i + 1 < n && bytes[i + 1] == b'\\' {
                    i += 2;
                    break;
                }
                i += 1;
            }
            i - start
        }
        // Charset designation: ESC ( X
        b'(' | b')' | b'*' | b'+' => {
            if start + 2 < n && bytes[start + 2] < 0x80 {
                3
            } else {
                2
            }
        }
        // Single-char ESC sequence
        b => {
            if b < 0x80 {
                2
            } else {
                1
            }
        }
    }
}

/// Strip raw ANSI/OSC escape sequences and dangerous control chars (keeping `\n` and `\t`)
/// from untrusted text BEFORE Markdown parsing or wrapping.
fn sanitize_raw(s: &str) -> Cow<'_, str> {
    if !s.chars().any(|c| c.is_control() && c != '\n' && c != '\t') {
        return Cow::Borrowed(s);
    }
    let bytes = s.as_bytes();
    let n = bytes.len();
    let mut out = String::with_capacity(n);
    let mut i = 0usize;
    while i < n {
        if bytes[i] == 0x1b {
            i += ansi_seq_len(bytes, i);
            continue;
        }
        let ch = s[i..].chars().next().unwrap();
        let clen = ch.len_utf8();
        if ch == '\u{9b}' {
            // 8-bit CSI
            i += clen;
            while i < n {
                let b = bytes[i];
                i += 1;
                if (0x40..=0x7e).contains(&b) {
                    break;
                }
            }
            continue;
        }
        if ch == '\u{9d}' {
            // 8-bit OSC
            i += clen;
            while i < n {
                let c2 = s[i..].chars().next().unwrap();
                i += c2.len_utf8();
                if c2 == '\x07' || c2 == '\u{9c}' {
                    break;
                }
                if c2 == '\x1b' && i < n && bytes[i] == b'\\' {
                    i += 1;
                    break;
                }
            }
            continue;
        }
        if ch == '\r' {
            i += 1;
            continue;
        }
        if ch == '\n' || ch == '\t' || !ch.is_control() {
            out.push(ch);
        }
        i += clen;
    }
    Cow::Owned(out)
}

/// Text the user is asked to approve, with what `sanitize_raw` would drop, and what a terminal
/// hides or reorders, spelled out: a shell runs those bytes, so they mustn't go unseen.
fn reveal(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.replace("\r\n", "\n").chars() {
        match c {
            '\n' | '\t' => out.push(c),
            '\u{ad}' | '\u{34f}' | '\u{61c}' | '\u{115f}' | '\u{1160}' | '\u{180e}' | '\u{200b}' | '\u{200e}' | '\u{200f}'
            | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{3164}' | '\u{feff}' | '\u{ffa0}' | '\u{e0000}'..='\u{e007f}' => {
                out.extend(c.escape_unicode())
            }
            c if c.is_control() => out.extend(c.escape_default()),
            c => out.push(c),
        }
    }
    out
}

/// Sanitize pasted text for the multiline editor: normalize line endings, expand `\t` to 4 spaces, strip escapes.
fn sanitize_paste(s: &str) -> String {
    let norm = s.replace("\r\n", "\n").replace('\r', "\n");
    let clean = sanitize_raw(&norm);
    clean.replace('\t', "    ")
}

/// Sanitize pasted text for single-line `reply` mode: strip escapes, newlines, and control chars.
fn sanitize_reply_paste(s: &str) -> String {
    let clean = sanitize_raw(s);
    clean
        .chars()
        .filter_map(|c| match c {
            '\n' | '\r' => None,
            '\t' => Some(' '),
            c if c.is_control() => None,
            c => Some(c),
        })
        .collect()
}

/// Strip all ANSI CSI and OSC sequences (used when `NO_COLOR` / `TERM=dumb`).
fn strip_ansi(s: &str) -> String {
    if !s.contains('\x1b') {
        return s.to_string();
    }
    let bytes = s.as_bytes();
    let n = bytes.len();
    let mut out = String::with_capacity(n);
    let mut i = 0;
    while i < n {
        if bytes[i] == 0x1b {
            i += ansi_seq_len(bytes, i);
        } else {
            let ch = s[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

fn k(n: u64) -> String {
    match n {
        1_000_000.. => format!("{:.1}M", n as f64 / 1e6),
        1000.. => format!("{}k", n / 1000),
        _ => n.to_string(),
    }
}

fn cw(c: char) -> usize {
    c.width().unwrap_or(0)
}

/// Display width, ignoring ANSI CSI and OSC escape sequences.
fn vis(s: &str) -> usize {
    let bytes = s.as_bytes();
    let n = bytes.len();
    let mut width = 0usize;
    let mut i = 0usize;
    while i < n {
        if bytes[i] == 0x1b {
            i += ansi_seq_len(bytes, i);
        } else {
            let ch = s[i..].chars().next().unwrap();
            width += cw(ch);
            i += ch.len_utf8();
        }
    }
    width
}

/// First line of plain text cut to `w` columns, ending in "…" when shortened.
/// Returns `""` when `w == 0`.
fn trunc(s: &str, w: usize) -> String {
    if w == 0 {
        return String::new();
    }
    let clean = sanitize_raw(s);
    let expanded = clean.replace('\t', "    ");
    let first: String = expanded.lines().next().unwrap_or("").chars().filter(|c| !c.is_control()).collect();
    if vis(&first) <= w {
        return first;
    }
    if w == 1 {
        return "…".into();
    }
    let (mut o, mut n) = (String::new(), 0);
    for c in first.chars() {
        if n + cw(c) + 1 > w {
            break;
        }
        n += cw(c);
        o.push(c);
    }
    o + "…"
}

#[derive(Clone, Default)]
struct SgrState {
    bold: bool,
    dim: bool,
    italic: bool,
    underline: bool,
    reverse: bool,
    strike: bool,
    fg: Option<String>,
    bg: Option<String>,
    osc8: Option<String>,
}

impl SgrState {
    fn reset_sgr(&mut self) {
        self.bold = false;
        self.dim = false;
        self.italic = false;
        self.underline = false;
        self.reverse = false;
        self.strike = false;
        self.fg = None;
        self.bg = None;
    }

    fn apply(&mut self, seq: &str) {
        if seq.starts_with("\x1b]8;") {
            // OSC 8 hyperlink open/close: `\x1b]8;;<url>\x1b\\` or `\x1b]8;;\x07`.
            let inner = seq
                .strip_prefix("\x1b]8;")
                .unwrap_or("")
                .trim_end_matches('\x07')
                .trim_end_matches("\x1b\\");
            let url = inner.split_once(';').map_or("", |(_, u)| u);
            if url.is_empty() {
                self.osc8 = None;
            } else {
                self.osc8 = Some(seq.to_string());
            }
            return;
        }
        let Some(body) = seq.strip_prefix("\x1b[").and_then(|s| s.strip_suffix('m')) else {
            return;
        };
        if body.is_empty() {
            self.reset_sgr();
            return;
        }
        let codes: Vec<&str> = body.split(';').collect();
        let mut i = 0;
        while i < codes.len() {
            match codes[i] {
                "" | "0" => self.reset_sgr(),
                "1" => self.bold = true,
                "2" => self.dim = true,
                "3" => self.italic = true,
                "4" => self.underline = true,
                "7" => self.reverse = true,
                "9" => self.strike = true,
                "22" => {
                    self.bold = false;
                    self.dim = false;
                }
                "23" => self.italic = false,
                "24" => self.underline = false,
                "27" => self.reverse = false,
                "29" => self.strike = false,
                "39" => self.fg = None,
                "49" => self.bg = None,
                "38" => {
                    if i + 2 < codes.len() && codes[i + 1] == "5" {
                        self.fg = Some(format!("38;5;{}", codes[i + 2]));
                        i += 2;
                    } else if i + 4 < codes.len() && codes[i + 1] == "2" {
                        self.fg = Some(format!("38;2;{};{};{}", codes[i + 2], codes[i + 3], codes[i + 4]));
                        i += 4;
                    }
                }
                "48" => {
                    if i + 2 < codes.len() && codes[i + 1] == "5" {
                        self.bg = Some(format!("48;5;{}", codes[i + 2]));
                        i += 2;
                    } else if i + 4 < codes.len() && codes[i + 1] == "2" {
                        self.bg = Some(format!("48;2;{};{};{}", codes[i + 2], codes[i + 3], codes[i + 4]));
                        i += 4;
                    }
                }
                c => {
                    if let Ok(num) = c.parse::<u16>() {
                        if (30..=37).contains(&num) || (90..=97).contains(&num) {
                            self.fg = Some(c.to_string());
                        } else if (40..=47).contains(&num) || (100..=107).contains(&num) {
                            self.bg = Some(c.to_string());
                        }
                    }
                }
            }
            i += 1;
        }
    }

    fn emit(&self) -> String {
        let mut out = String::new();
        if self.bold {
            out.push_str("\x1b[1m");
        }
        if self.dim {
            out.push_str("\x1b[2m");
        }
        if self.italic {
            out.push_str("\x1b[3m");
        }
        if self.underline {
            out.push_str("\x1b[4m");
        }
        if self.reverse {
            out.push_str("\x1b[7m");
        }
        if self.strike {
            out.push_str("\x1b[9m");
        }
        if let Some(fg) = &self.fg {
            out.push_str(&format!("\x1b[{fg}m"));
        }
        if let Some(bg) = &self.bg {
            out.push_str(&format!("\x1b[{bg}m"));
        }
        if let Some(osc) = &self.osc8 {
            out.push_str(osc);
        }
        out
    }

    fn close_row(&self, row: &mut String) {
        if self.osc8.is_some() {
            row.push_str("\x1b]8;;\x1b\\");
        }
        row.push_str(RST);
    }
}

/// Plain text wrapped to `w` columns (honouring newlines), at most `cap` rows;
/// the last kept row ends in "…" when text was dropped.
fn wrap_capped(s: &str, w: usize, cap: usize) -> Vec<String> {
    let w = w.max(1);
    let mut out: Vec<String> = s
        .replace('\t', "    ")
        .lines()
        .flat_map(|l| if l.trim().is_empty() { vec![String::new()] } else { wrap(l, w) })
        .map(|l| l.trim_end().to_string())
        .collect();
    while out.last().is_some_and(String::is_empty) {
        out.pop();
    }
    if out.is_empty() {
        out.push(String::new());
    }
    let cap = cap.max(1);
    if out.len() > cap {
        out.truncate(cap);
        let last = out.pop().unwrap_or_default();
        let mut t = trunc(&last, w.saturating_sub(1).max(1));
        if t.ends_with('…') {
            t.pop();
        }
        t.push('…');
        out.push(t);
    }
    out
}

/// Word-wrap a line that may contain ANSI styles/OSC 8 hyperlinks; tracked SGR state carries over
/// accurately across breaks, `\t` expands to 4 spaces, and wide chars never overflow `w`.
fn wrap(s: &str, w: usize) -> Vec<String> {
    let w = w.max(1);
    let mut rows = vec![];
    let mut cur = String::new();
    let mut n = 0usize;
    let mut sgr = SgrState::default();
    let mut brk: Option<(usize, usize, SgrState)> = None;

    let push_char = |c: char,
                     rows: &mut Vec<String>,
                     cur: &mut String,
                     n: &mut usize,
                     sgr: &SgrState,
                     brk: &mut Option<(usize, usize, SgrState)>| {
        let wch = cw(c);
        if *n + wch > w && *n > 0 {
            if let Some((b, bw, brk_sgr)) = brk.take() {
                let rest = cur.split_off(b);
                brk_sgr.close_row(cur);
                rows.push(std::mem::take(cur));
                *cur = format!("{}{rest}", brk_sgr.emit());
                *n = n.saturating_sub(bw);
            }
            // If still overflowing (e.g. narrow `bw` + wide CJK char), hard-wrap cleanly.
            if *n + wch > w && *n > 0 {
                sgr.close_row(cur);
                rows.push(std::mem::take(cur));
                *cur = sgr.emit();
                *n = 0;
                *brk = None;
            }
        }
        cur.push(c);
        *n += wch;
        if c == ' ' {
            *brk = Some((cur.len(), *n, sgr.clone()));
        }
    };

    let bytes = s.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    while i < len {
        if bytes[i] == 0x1b {
            let slen = ansi_seq_len(bytes, i);
            let seq = &s[i..i + slen];
            sgr.apply(seq);
            cur.push_str(seq);
            i += slen;
            continue;
        }
        let ch = s[i..].chars().next().unwrap();
        i += ch.len_utf8();
        if ch == '\t' {
            for _ in 0..4 {
                push_char(' ', &mut rows, &mut cur, &mut n, &sgr, &mut brk);
            }
            continue;
        }
        if ch.is_control() {
            continue;
        }
        push_char(ch, &mut rows, &mut cur, &mut n, &sgr, &mut brk);
    }
    sgr.close_row(&mut cur);
    rows.push(cur);
    rows
}

/// Input rows wrapped to `w` plus the caret's (row, column).
#[cfg(test)]
fn wrap_input(input: &[char], cur: usize, w: usize) -> (Vec<String>, usize, usize) {
    let w = w.max(1);
    let mut rows = vec![String::new()];
    let (mut col, mut caret) = (0, (0, 0));
    for (i, &ch) in input.iter().enumerate() {
        let wch = if ch == '\n' { 0 } else { cw(ch) };
        if ch != '\n' && col > 0 && col + wch > w {
            rows.push(String::new());
            col = 0;
        }
        if i == cur {
            caret = (rows.len() - 1, col);
        }
        if ch == '\n' {
            rows.push(String::new());
            col = 0;
        } else {
            rows.last_mut().unwrap().push(ch);
            col += wch;
        }
    }
    if cur == input.len() {
        if col >= w {
            rows.push(String::new());
            col = 0;
        }
        caret = (rows.len() - 1, col);
    }
    (rows, caret.0, caret.1)
}

/// A stored paste/image placeholder rendered as a styled chip in the chat input.
struct Chip {
    token: Vec<char>,
    styled: String,
    width: usize,
}

fn chip_catalog(pastes: &HashMap<String, String>, images: &HashMap<String, String>) -> Vec<Chip> {
    let label = |tok: &str| {
        tok.strip_prefix("[ ").and_then(|s| s.strip_suffix(" ]")).unwrap_or(tok).to_string()
    };
    let mut chips = Vec::with_capacity(pastes.len() + images.len());
    for tok in images.keys() {
        let styled = format!("{BG_SELECT}{CYAN}{BOLD} ◈ {} {RST}", label(tok));
        chips.push(Chip { width: vis(&styled), token: tok.chars().collect(), styled });
    }
    for tok in pastes.keys() {
        let styled = format!("{BG_SELECT}{YELLOW}{BOLD} ≡ {} {RST}", label(tok));
        chips.push(Chip { width: vis(&styled), token: tok.chars().collect(), styled });
    }
    chips.sort_by(|a, b| b.token.len().cmp(&a.token.len()));
    chips
}

/// Input rows wrapped to `w`, drawing stored paste/image placeholders as chips,
/// plus the caret's (row, column).
fn wrap_input_chips(
    input: &[char],
    cur: usize,
    w: usize,
    pastes: &HashMap<String, String>,
    images: &HashMap<String, String>,
) -> (Vec<String>, usize, usize) {
    let w = w.max(1);
    let chips = chip_catalog(pastes, images);
    let mut rows = vec![String::new()];
    let (mut col, mut caret) = (0, (0, 0));
    let mut i = 0;
    while i < input.len() {
        if let Some(chip) = chips.iter().find(|c| input[i..].starts_with(&c.token)) {
            let len = chip.token.len();
            if col > 0 && col + chip.width > w {
                rows.push(String::new());
                col = 0;
            }
            if cur >= i && cur < i + len {
                let off = cur - i;
                let cc = if chip.width == 0 {
                    0
                } else {
                    ((off * chip.width) / len).min(chip.width - 1)
                };
                caret = (rows.len() - 1, col + cc);
            }
            rows.last_mut().unwrap().push_str(&chip.styled);
            col += chip.width;
            i += len;
            continue;
        }
        let ch = input[i];
        let wch = if ch == '\n' { 0 } else { cw(ch) };
        if ch != '\n' && col > 0 && col + wch > w {
            rows.push(String::new());
            col = 0;
        }
        if i == cur {
            caret = (rows.len() - 1, col);
        }
        if ch == '\n' {
            rows.push(String::new());
            col = 0;
        } else {
            rows.last_mut().unwrap().push(ch);
            col += wch;
        }
        i += 1;
    }
    if cur == input.len() {
        if col >= w {
            rows.push(String::new());
            col = 0;
        }
        caret = (rows.len() - 1, col);
    }
    (rows, caret.0, caret.1)
}

/// Detect an active `@<query>` token at cursor `cur`, returning `(token_start, token_end, query)`.
fn at_token(input: &[char], cur: usize) -> Option<(usize, usize, String)> {
    if cur == 0 || cur > input.len() {
        return None;
    }
    let mut start = cur;
    while start > 0 && !input[start - 1].is_whitespace() {
        start -= 1;
    }
    if start >= input.len() || input[start] != '@' {
        return None;
    }
    if start > 0 && !input[start - 1].is_whitespace() && !matches!(input[start - 1], '(' | '[' | ':' | ',') {
        return None;
    }
    // Don't re-trigger on an already-quoted `@"..."` token.
    if input.get(start + 1) == Some(&'"') {
        return None;
    }
    let mut end = cur;
    while end < input.len() && !input[end].is_whitespace() {
        end += 1;
    }
    let query: String = input[start + 1..cur].iter().collect();
    Some((start, end, query))
}

/// Fuzzy-score a workspace path against a query (subsequence + filename/prefix/boundary boost).
fn fuzzy_score(path: &str, query: &str) -> Option<i32> {
    if query.is_empty() {
        return Some(-(path.len() as i32));
    }
    let p_low = path.to_lowercase();
    let q_low = query.to_lowercase();
    let p_chars: Vec<char> = p_low.chars().collect();
    let q_chars: Vec<char> = q_low.chars().collect();

    // Verify subsequence match while accumulating positional bonuses.
    let mut qi = 0usize;
    let mut score = 0i32;
    let mut prev_match: Option<usize> = None;
    for (pi, &pc) in p_chars.iter().enumerate() {
        if qi < q_chars.len() && pc == q_chars[qi] {
            if let Some(pm) = prev_match {
                if pm + 1 == pi {
                    score += 25;
                }
            }
            if pi == 0 || matches!(p_chars[pi - 1], '/' | '\\' | '_' | '-' | '.') {
                score += 30;
            }
            prev_match = Some(pi);
            qi += 1;
        }
    }
    if qi < q_chars.len() {
        return None;
    }

    let fname = p_low.rsplit(['/', '\\']).next().unwrap_or(&p_low);
    if fname == q_low {
        score += 1000;
    } else if fname.starts_with(&q_low) {
        score += 600;
    } else if p_low.starts_with(&q_low) {
        score += 500;
    } else if fname.contains(&q_low) {
        score += 350;
    } else if p_low.contains(&q_low) {
        score += 200;
    }
    score -= (path.len() as i32).min(200);
    Some(score)
}

fn fuzzy_rank_files(files: &[String], query: &str, limit: usize) -> Vec<String> {
    let mut scored: Vec<(i32, &String)> = files
        .iter()
        .filter_map(|p| fuzzy_score(p, query).map(|s| (s, p)))
        .collect();
    scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(b.1)));
    scored.into_iter().take(limit).map(|(_, p)| p.clone()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    pub(super) fn test_ui() -> (Ui, mpsc::Receiver<Cmd>) {
        let (ctx, crx) = mpsc::channel::<Cmd>();
        let auto = Arc::new(AtomicBool::new(false));
        let cancel = Arc::new(AtomicBool::new(false));
        let paused = Arc::new(AtomicBool::new(false));
        let pause_ack = Arc::new(AtomicBool::new(false));
        let opts = Opts {
            model: "test-model".into(),
            effort: None,
            fast: false,
            keepalive_min: 0,
            anthropic: true,
            slim: false,
        };
        let mut ui = Ui::new(ctx, auto, cancel, paused, pause_ack, opts, Stats::default());
        // Other tests have jobs running.
        ui.jobs = Vec::new;
        (ui, crx)
    }

    fn key(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, modifiers)
    }

    #[test]
    fn finished_replies_keep_one_copy_of_their_rows() {
        let (mut ui, _rx) = test_ui();
        ui.running = true;
        ui.reduced_motion = true;
        ui.on_ev(Ev::TextStart);
        ui.on_ev(Ev::Text("First paragraph.\n\nSecond paragraph.\n\nThird.".into()));
        ui.viewport(80, 20);
        let it = ui.items.last().unwrap();
        assert!(it.cache.as_ref().is_some_and(|c| !c.prefix_lines.is_empty()), "streaming builds on the rows so far");
        let rows = it.lines.clone();
        ui.running = false;
        ui.viewport(80, 20);
        let it = ui.items.last().unwrap();
        assert!(it.cache.is_none());
        assert_eq!(it.lines, rows);
    }

    #[test]
    fn mod_subcommands_complete_and_dispatch_locally() {
        let (mut ui, rx) = test_ui();
        for alias in ["/mods", "/plugins"] {
            ui.set_input(&format!("{alias} ena"));
            ui.on_key(key(KeyCode::Tab, KeyModifiers::NONE));
            assert_eq!(ui.input.iter().collect::<String>(), format!("{alias} enable "));
            assert!(ui.menu().is_empty());
        }
        ui.command("mods help");
        assert!(ui.items.iter().any(|it| matches!(&it.kind, Kind::Note(s) if s.contains("/mods install"))));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn presentation_preserves_drafts_and_existing_views() {
        let (mut ui,_) = test_ui();
        ui.set_input("draft");
        let (tx,rx)=mpsc::channel();
        ui.on_ev(Ev::Present(crate::agent::Presentation::Markdown("# Done".into()),tx.clone()));
        rx.recv().unwrap().unwrap();
        assert!(ui.frame(80,24).0.iter().any(|r|r.contains("Done")));
        ui.on_ev(Ev::Present(crate::agent::Presentation::Timeline,tx));
        assert!(rx.recv().unwrap().is_err());
        ui.on_key(key(KeyCode::Esc,KeyModifiers::NONE));
        assert_eq!(ui.input.iter().collect::<String>(),"draft");
        let (tx,rx)=mpsc::channel();
        ui.finish_preview(Instant::now(),Ok(vec!["late".into()]),Some(tx));
        assert!(rx.recv().unwrap().is_err());
        assert!(ui.panel.is_none());
    }

    #[test]
    fn paste_placeholders_expand_to_full_content() {
        let (mut ui, crx) = test_ui();
        // A short single-line paste stays inline.
        ui.handle(Msg::Term(Event::Paste("hello world".into())));
        assert_eq!(ui.input.iter().collect::<String>(), "hello world");
        ui.set_input("");
        // A long multiline paste collapses to one placeholder.
        let long: String = (1..=42).map(|i| format!("line {i}\n")).collect();
        ui.handle(Msg::Term(Event::Paste(long.clone())));
        assert_eq!(ui.input.iter().collect::<String>(), "[ pasted 42 lines ] ");
        assert!(ui.pastes.contains_key("[ pasted 42 lines ]"));
        // Same line count gets a distinct placeholder.
        ui.set_input("");
        ui.handle(Msg::Term(Event::Paste(long.clone())));
        assert_eq!(ui.input.iter().collect::<String>(), "[ pasted 42 lines #2 ] ");
        // Sending expands the placeholder back to the pasted content for the model.
        ui.set_input("[ pasted 42 lines ]");
        ui.on_key(key(KeyCode::Enter, KeyModifiers::NONE));
        let Ok(Cmd::Prompt(sent)) = crx.try_recv() else { panic!("expected prompt") };
        assert_eq!(sent.trim_end(), long.trim_end());
        // Image pastes become numbered tokens and expand to their path.
        ui.set_input("");
        ui.handle(Msg::ImagePasted(Ok("/tmp/shot one.png".into())));
        assert_eq!(ui.input.iter().collect::<String>(), "[ Image 1 ] ");
        ui.handle(Msg::ImagePasted(Ok("/tmp/two.png".into())));
        assert_eq!(ui.input.iter().collect::<String>(), "[ Image 1 ] [ Image 2 ] ");
        assert_eq!(ui.expand_tokens("look [ Image 1 ] [ Image 2 ]"), "look \"/tmp/shot one.png\" /tmp/two.png");
    }

    #[test]
    fn paste_placeholders_render_as_chips_in_input() {
        let (mut ui, crx) = test_ui();
        let long: String = (1..=42).map(|i| format!("line {i}\n")).collect();
        ui.handle(Msg::Term(Event::Paste(long.clone())));
        ui.handle(Msg::ImagePasted(Ok("/tmp/shot.png".into())));
        assert_eq!(ui.input.iter().collect::<String>(), "[ pasted 42 lines ] [ Image 1 ] ");
        let (rows, _) = ui.frame(80, 30);
        let plain: String = rows.iter().map(|r| strip_ansi(r)).collect::<Vec<_>>().join("\n");
        assert!(plain.contains("≡ pasted 42 lines"), "{plain}");
        assert!(plain.contains("◈ Image 1"), "{plain}");
        assert!(!plain.contains("[ pasted 42 lines ]"), "{plain}");
        assert!(!plain.contains("[ Image 1 ]"), "{plain}");
        assert!(rows.iter().any(|r| r.contains(BG_SELECT) && strip_ansi(r).contains("Image 1")));
        assert!(rows.iter().any(|r| r.contains(BG_SELECT) && strip_ansi(r).contains("pasted 42 lines")));
        // Markers only render as chips when they exist in the stores.
        let (rows, _) = {
            let fresh = test_ui().0;
            let mut fresh = fresh;
            fresh.set_input("[ Image 9 ]");
            fresh.frame(80, 30)
        };
        let plain: String = rows.iter().map(|r| strip_ansi(r)).collect::<Vec<_>>().join("\n");
        assert!(plain.contains("[ Image 9 ]"), "{plain}");
        // The caret tracks chips and editing still submits the expanded paste.
        let n_before = ui.input.len();
        ui.cur = n_before;
        let (_, (_, cy)) = ui.frame(80, 30);
        assert!(cy > 0);
        ui.on_key(key(KeyCode::Backspace, KeyModifiers::NONE));
        ui.on_key(key(KeyCode::Backspace, KeyModifiers::NONE));
        assert_eq!(ui.input.iter().collect::<String>(), "[ pasted 42 lines ] [ Image 1 ");
        let (rows, _) = ui.frame(80, 30);
        let plain: String = rows.iter().map(|r| strip_ansi(r)).collect::<Vec<_>>().join("\n");
        assert!(plain.contains("≡ pasted 42 lines"), "{plain}");
        assert!(!plain.contains("◈ Image 1"), "{plain}");
        ui.set_input("[ pasted 42 lines ] [ Image 1 ] ");
        ui.handle(Msg::Term(Event::Paste("x".into())));
        ui.on_key(key(KeyCode::Left, KeyModifiers::NONE));
        let (rows, _) = ui.frame(80, 30);
        let plain: String = rows.iter().map(|r| strip_ansi(r)).collect::<Vec<_>>().join("\n");
        assert!(plain.contains("≡ pasted 42 lines"), "{plain}");
        assert!(plain.contains("◈ Image 1"), "{plain}");
        ui.set_input("[ pasted 42 lines ]");
        ui.on_key(key(KeyCode::Enter, KeyModifiers::NONE));
        let Ok(Cmd::Prompt(sent)) = crx.try_recv() else { panic!("expected prompt") };
        assert_eq!(sent.trim_end(), long.trim_end());
    }

    fn question(text: &str, options: &[&str], tx: mpsc::Sender<Option<String>>) -> Ev {
        Ev::Input(tools::Question { text: text.into(), options: options.iter().map(|o| o.to_string()).collect() }, tx)
    }

    /// Moves the open question past `ASK_ENTER_GUARD`.
    fn settle(ui: &mut Ui) {
        ui.reply.as_mut().unwrap().shown_at = Instant::now() - Duration::from_secs(1);
    }

    fn typed(ui: &mut Ui, text: &str) {
        text.chars().for_each(|c| ui.on_key(key(KeyCode::Char(c), KeyModifiers::NONE)));
    }

    fn click_answer(ui: &mut Ui, n: usize) {
        let spot = *ui.pointer.spots.iter().find(|s| s.hit == Hit::Answer(n)).expect("answer on screen");
        for kind in [MouseEventKind::Down(MouseButton::Left), MouseEventKind::Up(MouseButton::Left)] {
            mouse(ui, kind, spot.from + 3, spot.y);
        }
    }

    const PLANS: [&str; 3] = [
        "2 agents (recommended): one per part, then I join",
        "4 agents: read / write / test / review, each in a checkout of its own so nobody waits",
        "just me",
    ];

    #[test]
    fn a_picked_option_comes_back_whole() {
        let (mut ui, _crx) = test_ui();
        ui.set_input("my draft");
        for (n, plan) in PLANS.iter().enumerate() {
            for way in ["digit", "arrows", "click"] {
                let (tx, rx) = mpsc::channel();
                ui.on_ev(question("How many agents (roughly)?", &PLANS, tx));
                ui.frame(60, 24);
                let answer = |ui: &mut Ui| {
                    if way == "click" {
                        return click_answer(ui, n);
                    }
                    if way == "digit" {
                        typed(ui, &(n + 1).to_string());
                    } else {
                        ui.reply.as_mut().unwrap().pick(0);
                        (0..n).for_each(|_| ui.on_key(key(KeyCode::Down, KeyModifiers::NONE)));
                    }
                    ui.on_key(key(KeyCode::Enter, KeyModifiers::NONE));
                };
                answer(&mut ui);
                ui.reply.as_mut().unwrap().digits = None;
                assert!(rx.try_recv().is_err(), "a {way} answered a question that just came up");
                settle(&mut ui);
                answer(&mut ui);
                assert_eq!(rx.try_recv().ok(), Some(Some(plan.to_string())), "{way}");
                assert_eq!(ui.input.iter().collect::<String>(), "my draft");
            }
        }
    }

    #[test]
    fn a_question_takes_an_own_answer() {
        let (mut ui, _crx) = test_ui();
        ui.set_input("my draft");
        let mut ask = |write: &dyn Fn(&mut Ui)| {
            let (tx, rx) = mpsc::channel();
            ui.on_ev(question("How many?", &PLANS, tx));
            settle(&mut ui);
            ui.frame(60, 24);
            write(&mut ui);
            ui.on_key(key(KeyCode::Enter, KeyModifiers::NONE));
            let answer = rx.try_recv().ok().flatten();
            ui.on_key(key(KeyCode::Esc, KeyModifiers::NONE));
            answer
        };
        // Digits that pick an option still start a longer answer.
        for text in ["20", "2 agents, 1 tester", "7", "no: 3 / 4"] {
            assert_eq!(ask(&|ui| typed(ui, text)).as_deref(), Some(text));
        }
        assert_eq!(ask(&|ui| { click_answer(ui, 3); typed(ui, "2") }).as_deref(), Some("2"));
        assert_eq!(ask(&|ui| ui.paste("one\r\ntwo\n")).as_deref(), Some("one two"));
        // An option picked after all goes before what was typed; an empty answer isn't sent.
        assert_eq!(ask(&|ui| { typed(ui, "x"); ui.on_key(key(KeyCode::Up, KeyModifiers::NONE)) }).as_deref(), Some("just me"));
        assert_eq!(ask(&|ui| click_answer(ui, 3)), None);
    }

    #[test]
    fn every_option_can_be_reached_and_read() {
        let options: Vec<String> = (1..=12).map(|n| format!("choice number {n}: {}", "words that explain it ".repeat(n))).collect();
        let options: Vec<&str> = options.iter().map(|o| o.trim()).collect();
        for (w, h) in [(20, 6), (40, 9), (80, 24), (120, 50)] {
            let (mut ui, _crx) = test_ui();
            let (tx, rx) = mpsc::channel();
            ui.on_ev(question(&"Which of these many choices is it? ".repeat(6), &options, tx));
            settle(&mut ui);
            let mut seen = String::new();
            for _ in 0..700 {
                let (rows, caret) = ui.frame(w, h);
                let plain: Vec<String> = rows.iter().map(|r| strip_ansi(r)).collect();
                assert!(rows.len() == h && rows.iter().all(|r| vis(r) <= w), "{plain:#?}");
                assert!((caret.1 as usize) < h && plain.iter().any(|r| r.contains("> type")), "{plain:#?}");
                assert!(ui.reply.as_ref().unwrap().own() || plain.iter().any(|r| r.contains('❯')) || ui.reply.as_ref().unwrap().cut.0, "{plain:#?}");
                assert!(plain.iter().any(|r| r.contains("esc")), "{plain:#?}");
                seen += &plain.concat();
                ui.on_key(key(KeyCode::Down, KeyModifiers::NONE));
            }
            for n in 1..=12 {
                assert!(seen.contains(&format!("{n:>2}. choice")), "{n} at {w}x{h}");
            }
            typed(&mut ui, "x");
            ui.on_key(key(KeyCode::Up, KeyModifiers::NONE));
            typed(&mut ui, "12");
            ui.on_key(key(KeyCode::Enter, KeyModifiers::NONE));
            assert_eq!(rx.try_recv().ok().flatten().as_deref(), Some(options[11]));
        }
    }

    #[test]
    fn questions_hide_nothing_and_never_keep_a_tool_waiting() {
        let (mut ui, _crx) = test_ui();
        ui.set_input("my draft");
        let (tx, rx) = mpsc::channel();
        let (tx2, rx2) = mpsc::channel();
        ui.on_ev(question("first line\nsecond \x1b[2J\x1b]0;evil\x07 \u{202e}line", &["ok\x1b[8m, delete it all", "a\nb"], tx));
        ui.on_ev(question("next?", &[], tx2));
        let raw = ui.frame(70, 24).0.join("\n");
        let plain = strip_ansi(&raw);
        assert!(!raw.contains("\x1b[2J") && !raw.contains("\x1b[8m") && !raw.contains('\u{202e}'));
        assert!(plain.contains("evil") && plain.contains("\\u{202e}line") && plain.contains("delete it all"), "{plain}");
        // Neither a toast nor streamed text moves the box.
        let at = |ui: &mut Ui| {
            ui.frame(70, 24);
            ui.pointer.spots.iter().find(|s| s.hit == Hit::Answer(0)).unwrap().y
        };
        let was = at(&mut ui);
        ui.show_toast("something", true);
        ui.on_ev(Ev::Text("more\ntext\n".repeat(9)));
        assert_eq!(at(&mut ui), was);
        // Interrupting lets both tools go on.
        ui.running = true;
        ui.interrupt();
        assert!(matches!(rx.try_recv(), Err(mpsc::TryRecvError::Disconnected)));
        assert!(matches!(rx2.try_recv(), Err(mpsc::TryRecvError::Disconnected)));
        assert_eq!(ui.input.iter().collect::<String>(), "my draft");
    }

    #[test]
    fn a_dismissed_question_makes_way_for_the_next() {
        let (mut ui, _crx) = test_ui();
        ui.set_input("my draft");
        let (tx, rx) = mpsc::channel();
        let (tx2, rx2) = mpsc::channel();
        ui.on_ev(question("one?", &PLANS, tx));
        ui.on_ev(question("two?", &PLANS, tx2));
        typed(&mut ui, "half an ans");
        ui.on_key(key(KeyCode::Esc, KeyModifiers::NONE));
        assert_eq!(rx.try_recv().ok(), Some(None));
        assert!(ui.input.is_empty() && ui.reply.as_ref().unwrap().q.text == "two?");
        ui.on_key(key(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert_eq!(rx2.try_recv().ok(), Some(None));
        assert_eq!(ui.input.iter().collect::<String>(), "my draft");
    }

    #[test]
    fn asking_a_question_notifies_user() {
        let (mut ui, _) = test_ui();
        let (tx, _rx) = mpsc::channel();
        ui.on_ev(question("Which port?", &["3000", "8080"], tx));
        let (toast, _, warn) = ui.toast.clone().expect("question toast");
        assert!(warn, "question toast should be marked warning");
        assert!(toast.contains("Which port?"), "{toast}");
    }

    #[test]
    fn palette_timeline_and_split_screen() {
        let (mut ui, rx) = test_ui();
        ui.set_input("draft");
        ui.on_key(key(KeyCode::Char('p'), KeyModifiers::CONTROL));
        ui.handle(Msg::Term(Event::Paste("tmln".into())));
        ui.on_key(key(KeyCode::Enter, KeyModifiers::NONE));
        assert!(matches!(ui.panel, Some(Panel::Timeline { .. })));
        assert_eq!(ui.input.iter().collect::<String>(), "draft");
        ui.checkpoints = vec![CheckpointSummary {
            id: 8,
            msg_index: 0,
            label: "edit".into(),
            timestamp: 1,
            files: vec!["abc".into()],
            checks: vec![],
        }];
        for code in [KeyCode::Down, KeyCode::Enter] {
            ui.on_key(key(code, KeyModifiers::NONE))
        }
        assert!(rx.try_recv().is_err());
        // Restoring waits for background work, and tests running in parallel
        // start background jobs: wait for them, and retry if one slipped in.
        let t = Instant::now();
        let restored = loop {
            while crate::agent::background_running() && t.elapsed() < Duration::from_secs(60) {
                thread::sleep(Duration::from_millis(20));
            }
            ui.panel = Some(Panel::Timeline { selected: 1, confirm: true });
            ui.on_key(key(KeyCode::Char('y'), KeyModifiers::NONE));
            match rx.try_recv() {
                Err(_) if t.elapsed() < Duration::from_secs(60) => continue,
                r => break r,
            }
        };
        assert!(matches!(restored, Ok(Cmd::Restore(8, 0))));
        ui.on_key(key(KeyCode::F(4), KeyModifiers::NONE));
        for w in [40, 83, 84, 120] {
            let rows = ui.frame(w, 24).0;
            assert!(rows.iter().all(|l| vis(l) <= w));
            if w >= 84 {
                assert!(rows.iter().any(|l| l.contains("Waiting for file activity")))
            }
        }
    }

    #[test]
    fn the_settings_panel_searches_masks_secrets_and_keeps_rejected_values() {
        let (mut ui, rx) = test_ui();
        let raw = serde_json::json!({"lsp": false, "brave_api_key": "abc123"});
        ui.panel = Some(Panel::Settings { query: String::new(), selected: 0, edit: None, raw, said: None });
        for (w, h) in [(20, 6), (40, 12), (100, 24)] {
            let rows = ui.frame(w, h).0;
            assert_eq!(rows.len(), h);
            assert!(rows.iter().all(|s| vis(s) <= w), "{w}x{h}");
        }
        ui.handle(Msg::Term(Event::Paste("brave".into())));
        let shown = strip_ansi(&ui.frame(100, 24).0.join("\n"));
        assert!(shown.contains("brave_api_key") && !shown.contains("abc123") && !shown.contains("read_lines"), "{shown}");

        let Some(Panel::Settings { query, .. }) = &mut ui.panel else { panic!("closed") };
        *query = "read_lines".into();
        ui.on_key(key(KeyCode::Enter, KeyModifiers::NONE));
        ui.on_key(key(KeyCode::Char('7'), KeyModifiers::NONE));
        ui.on_key(key(KeyCode::Enter, KeyModifiers::NONE));
        let Some(Panel::Settings { edit, said, .. }) = &ui.panel else { panic!("closed") };
        assert_eq!(edit.as_deref(), Some("7"));
        assert!(said.as_ref().is_some_and(|s| s.as_ref().is_err_and(|e| e.contains("from 50"))));
        ui.on_key(key(KeyCode::Esc, KeyModifiers::NONE));
        assert!(matches!(ui.panel, Some(Panel::Settings { edit: None, .. })));
        ui.on_key(key(KeyCode::Esc, KeyModifiers::NONE));
        assert!(ui.panel.is_none() && rx.try_recv().is_err());
    }

    #[test]
    fn local_panels_preserve_drafts_and_never_execute_history() {
        let (mut ui, rx) = test_ui();
        ui.hist = vec!["!echo hi".into(), "Review 文書".into(), "!echo hi".into()];
        ui.set_input("unfinished");
        ui.cur = 3;
        ui.evidence.record_edit("日本語.rs");
        ui.evidence.record_check("cargo test".into(), false, "error: broken");
        ui.on_key(key(KeyCode::F(2), KeyModifiers::NONE));
        for (w, h) in [(20, 6), (40, 12), (80, 24)] {
            let rows = ui.frame(w, h).0;
            assert_eq!(rows.len(), h);
            assert!(rows.iter().all(|s| vis(s) <= w));
            if w == 80 {
                assert!(strip_ansi(&rows.join("\n")).contains("cargo test"));
            }
        }
        ui.on_key(key(KeyCode::Esc, KeyModifiers::NONE));
        assert_eq!(ui.cur, 3);
        ui.on_key(key(KeyCode::Char('r'), KeyModifiers::CONTROL));
        ui.handle(Msg::Term(Event::Paste("文書".into())));
        assert_eq!(ui.input.iter().collect::<String>(), "unfinished");
        ui.on_key(key(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(ui.input.iter().collect::<String>(), "Review 文書");
        ui.on_key(key(KeyCode::Char('r'), KeyModifiers::CONTROL));
        ui.on_key(key(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(ui.input.iter().collect::<String>(), "!echo hi");
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn lottery_switches_to_the_winner_and_light_follows_the_model() {
        let (mut ui, rx) = test_ui();
        ui.command("lottery");
        assert!(ui.panel.is_none(), "no models to draw from yet");
        ui.models = vec![("test-model".into(), None), ("gpt-5.5".into(), Some(400_000))];
        ui.command("lottery");
        assert_eq!(ui.wake(), Some(Duration::from_millis(if cfg!(windows) { 33 } else { 16 })));
        ui.on_key(key(KeyCode::Enter, KeyModifiers::NONE));
        assert!(ui.panel.is_some() && rx.try_recv().is_err(), "Enter waits for the reels");
        ui.on_key(key(KeyCode::Esc, KeyModifiers::NONE));
        ui.reduced_motion = true;
        ui.command("lottery");
        for (w, h) in [(20, 8), (60, 18), (120, 36)] {
            let rows = ui.frame(w, h).0;
            assert!(rows.len() == h && rows.iter().all(|r| vis(r) <= w));
            assert!(strip_ansi(&rows.join("\n")).contains("gpt-5.5"), "{w}x{h}");
        }
        ui.on_key(key(KeyCode::Enter, KeyModifiers::NONE));
        assert!(matches!(rx.try_recv(), Ok(Cmd::Model(m)) if m == "gpt-5.5") && ui.panel.is_none());
        ui.o.model = "gpt-5.5".into();
        ui.frame(80, 24);
        assert_eq!(glow::glow(), glow::model_glow("gpt-5.5"));
    }

    #[test]
    fn welcome_atom_never_stops_and_reduced_motion_holds_it_still() {
        let (mut ui, _) = test_ui();
        ui.boot_at = Instant::now() - Duration::from_secs(3600);
        let before = ui.boot_time();
        thread::sleep(Duration::from_millis(5));
        assert!(ui.boot_time() > before);
        assert!(ui.wake().is_some_and(|d| d <= Duration::from_millis(60)));
        ui.reduced_motion = true;
        assert_eq!(ui.boot_time(), ui.boot_time());
        assert!(ui.wake().is_none_or(|d| d >= Duration::from_millis(500)));
    }

    #[test]
    fn menu_searches_descriptions_and_joins_the_composer() {
        let (mut ui, _) = test_ui();
        ui.reduced_motion = true;
        ui.set_input("/");
        assert_eq!(ui.menu()[0].label, "/model ");
        for (w, h) in [(20, 8), (40, 14), (80, 24), (120, 40)] {
            let rows = ui.frame(w, h).0;
            assert!(rows.len() == h && rows.iter().all(|r| vis(r) <= w), "{w}x{h}");
        }
        let screen = strip_ansi(&ui.frame(80, 24).0.join("\n"));
        assert!(screen.contains("├") && screen.contains("everyday"), "{screen}");
        ui.set_input("/slot");
        assert_eq!(ui.menu()[0].label, "/lottery");
        ui.set_input("/re");
        assert_eq!(ui.menu()[0].label, "/resume ");
        ui.models = vec![("gpt-5.5".into(), None)];
        ui.set_input("/model ");
        let rows = strip_ansi(&ui.menu_rows(80, 14).join("\n"));
        assert!(rows.contains("gpt-5.5") && !rows.contains("/model"), "{rows}");
    }

    #[test]
    fn markdown() {
        let mut c = false;
        assert_eq!(md("## Title", &mut c), format!("{BOLD}Title{RST}"));
        assert_eq!(md("- a **b** `c`", &mut c), format!("• a \x1b[1mb\x1b[22m {CYAN}c\x1b[39m"));
        md("```rust", &mut c);
        assert!(c);
        assert_eq!(md("**not bold**", &mut c), "**not bold**");
    }

    #[test]
    fn wrapping() {
        assert_eq!(wrap("hello world foo", 11), vec![format!("hello {RST}"), format!("world foo{RST}")]);
        assert_eq!(wrap("abcdef", 4), vec![format!("abcd{RST}"), format!("ef{RST}")]);
        assert_eq!(wrap(&format!("{BOLD}ab cd{RST}"), 3), vec![format!("{BOLD}ab {RST}"), format!("{BOLD}cd{RST}{RST}")]);
        assert_eq!(vis(&format!("{RED}日本{RST}")), 4);
        assert_eq!(trunc("hello world", 6), "hello…");
        assert_eq!(wrap_input(&"ab\ncd".chars().collect::<Vec<_>>(), 4, 10), (vec!["ab".into(), "cd".into()], 1, 1));
    }

    #[test]
    fn sanitize_strips_ansi_and_osc() {
        let evil = "hi \x1b[31mred\x1b[0m \x1b]52;c;ZXZpbA==\x07 \x1b]8;;https://bad\x1b\\link\x1b]8;;\x1b\\\r\nnext\tcol\x07";
        assert_eq!(sanitize_raw(evil), "hi red  link\nnext\tcol");
        // Fast path returns Borrowed without allocation.
        assert!(matches!(sanitize_raw("plain text\nwith\ttabs"), Cow::Borrowed(_)));
        // 8-bit CSI sequence stripped.
        assert_eq!(sanitize_raw("a\u{9b}2Jb"), "ab");
    }

    #[test]
    fn trunc_zero_and_wide_char_wrap() {
        assert_eq!(trunc("hello", 0), "");
        assert_eq!(trunc("日本語", 0), "");
        assert_eq!(trunc("日本語", 1), "…");
        assert_eq!(trunc("日本語", 3), "日…");

        // Regression test: bw == 1 + cw == 2 must never overflow width w!
        for w in [2, 3, 4, 5] {
            for s in [" ab日", " a日本語", "x 日本語テスト", "\t日本"] {
                let rows = wrap(s, w);
                for r in &rows {
                    assert!(vis(r) <= w, "row {:?} width {} exceeded {} for input {:?}", r, vis(r), w, s);
                }
            }
        }

        // SGR state snapshot at break point (does not leak post-break color before word).
        let rows = wrap("hello \x1b[31mverylongword\x1b[0m", 8);
        assert_eq!(rows.len(), 3);
        assert!(!rows[0].contains("\x1b[31m"));
        assert!(rows[1].starts_with("\x1b[31m"));
        assert!(rows[2].starts_with("\x1b[31m"));
    }

    #[test]
    fn rich_markdown_features() {
        let doc = "\
# Heading One `fn`
## Heading **Two**
### Heading Three

> quoted *italic* and ~~struck~~ and ***both***

---

- [x] done task
- [ ] open task
1. ordered item

| Name | Score |
|:-----|------:|
| Alice | 95 |
| Bob | 100 |

```rust
// comment
pub fn add(a: usize, b: usize) -> usize {
    let msg = \"hi\";
    println!(\"{msg}\");
    a + b + 42
}
```

See [atom](https://example.com) now.";

        let rows = render_md(doc, 72);
        let joined = rows.join("\n");
        let plain = strip_ansi(&joined);

        // Headings with inline code/bold.
        assert!(joined.contains(UNDER) && joined.contains(ACCENT) && plain.contains("Heading One fn"));
        assert!(joined.contains(CYAN) && plain.contains("Heading Two"));
        assert!(plain.contains("Heading Three"));

        // Blockquote, italic, strikethrough, bold+italic.
        assert!(plain.contains("│ quoted italic and struck and both"));
        assert!(joined.contains(ITALIC) && joined.contains(STRIKE));

        // Horizontal rule.
        assert!(plain.contains("────────"));

        // Task list checkboxes & ordered list.
        assert!(plain.contains("✓ done task"));
        assert!(plain.contains("○ open task"));
        assert!(plain.contains("1. ordered item"));

        // Box-drawn aligned table.
        assert!(plain.contains('╭') && plain.contains('┼') && plain.contains('╰'));
        assert!(plain.contains("Alice") && plain.contains("100"));

        // Syntax-highlighted code block with top label and gutter.
        assert!(plain.contains("╭─ rust"));
        assert!(plain.contains("│ pub fn add"));
        assert!(joined.contains(MAGENTA)); // keywords
        assert!(joined.contains(GREEN)); // strings
        assert!(joined.contains(YELLOW)); // numbers
        assert!(joined.contains(CYAN)); // types & macros

        // OSC 8 hyperlink with proper display width.
        assert!(joined.contains("\x1b]8;;https://example.com\x1b\\"));
        assert_eq!(vis("\x1b]8;;https://example.com\x1b\\atom\x1b]8;;\x1b\\"), 4);

        // Tilde and 4-backtick fences + extract_last_code_block.
        let fenced = "~~~python\ndef hi():\n    return 1\n~~~\n\n````md\n```rust\nfn x() {}\n```\n````";
        let frows = render_md(fenced, 60);
        let fplain = strip_ansi(&frows.join("\n"));
        assert!(fplain.contains("╭─ python"));
        assert!(fplain.contains("╭─ md"));
        assert!(fplain.contains("│ ```rust"));
        assert_eq!(extract_last_code_block(fenced).as_deref(), Some("```rust\nfn x() {}\n```"));
    }

    #[test]
    fn incremental_stream_cache_matches_oneshot() {
        let msg = "First paragraph with **bold**.\n\n```rust\nfn main() {\n\n    println!(\"hi\");\n}\n```\n\nFinal paragraph here.";
        let mut oneshot = Item::new(Kind::Text(msg.into()));
        render_item(&mut oneshot, 60, false, false);

        let mut streamed = Item::streaming(Kind::Text(String::new()));
        for ch in msg.chars() {
            if let Kind::Text(s) = &mut streamed.kind {
                s.push(ch);
            }
            streamed.shown = streamed.text_len();
            render_item(&mut streamed, 60, false, false);
        }
        assert_eq!(streamed.lines, oneshot.lines);
    }

    #[test]
    fn batch_edit_diff_rendering() {
        let input = json!({
            "path": "src/demo.rs",
            "edits": [
                { "old_string": "let x = 1;\nlet y = 2;", "new_string": "let x = 10;\nlet y = 2;" },
                { "old_string": "fn old() {}", "new_string": "fn new_fn() {}" }
            ]
        });
        let lines = tool_lines(
            "edit",
            &input,
            Instant::now(),
            Some(Duration::from_millis(42)),
            "",
            Some(&(true, "edited src/demo.rs (2 edits, 2 replacements)".into())),
            80,
            false,
        );
        let joined = lines.join("\n");
        let plain = strip_ansi(&joined);
        assert!(plain.contains("42ms"), "expected completed tool duration in header: {plain}");
        assert!(plain.contains("@@ "), "expected unified diff hunk header in batch edit: {plain}");
        assert!(plain.contains("-let x = 1;"));
        assert!(plain.contains("+let x = 10;"));
        assert!(plain.contains("-fn old() {}"));
        assert!(plain.contains("+fn new_fn() {}"));
        assert!(joined.contains(RED) && joined.contains(GREEN) && joined.contains(CYAN));
    }

    #[test]
    fn fuzzy_file_matcher_ranking() {
        let files = vec![
            "docs/tutorial/intro.md".into(),
            "src/tui.rs".into(),
            "src/tools.rs".into(),
            "src/tests/unit_tui_extra.rs".into(),
            "Cargo.toml".into(),
        ];
        let ranked = fuzzy_rank_files(&files, "tui", 10);
        assert_eq!(ranked.first().map(String::as_str), Some("src/tui.rs"));
        assert!(ranked.contains(&"src/tests/unit_tui_extra.rs".into()));
        assert!(!ranked.contains(&"Cargo.toml".into()));

        // Exact filename match beats longer prefix.
        let ranked2 = fuzzy_rank_files(&files, "tui.rs", 10);
        assert_eq!(ranked2.first().map(String::as_str), Some("src/tui.rs"));

        // `@token` detection.
        let chars: Vec<char> = "check @src/tui please".chars().collect();
        assert_eq!(at_token(&chars, 14), Some((6, 14, "src/tui".into())));
    }

    #[test]
    fn reply_mode_is_strictly_isolated() {
        let (mut ui, crx) = test_ui();
        ui.hist.push("previous command".into());
        ui.hidx = ui.hist.len();
        ui.set_input("draft prompt");
        let hist_before = ui.hist.len();

        let (tx, rx) = mpsc::channel();
        ui.on_ev(question("Password:", &[], tx));

        // Type a secret.
        for c in "s3cr3t".chars() {
            ui.on_key(key(KeyCode::Char(c), KeyModifiers::NONE));
        }
        // Up must NOT pull history when options is empty!
        ui.on_key(key(KeyCode::Up, KeyModifiers::NONE));
        assert_eq!(ui.input.iter().collect::<String>(), "s3cr3t");

        // Ctrl+Enter must NOT call send_now() or leak secret to Cmd::Prompt / history!
        ui.on_key(key(KeyCode::Enter, KeyModifiers::CONTROL));
        assert!(crx.try_recv().is_err(), "Ctrl+Enter leaked command in reply mode!");
        assert_eq!(ui.hist.len(), hist_before, "secret leaked to history!");
        assert!(ui.reply.is_some());

        // Ctrl+D must NOT quit in reply mode!
        ui.input.clear();
        ui.cur = 0;
        ui.on_key(key(KeyCode::Char('d'), KeyModifiers::CONTROL));
        assert!(!ui.quit, "Ctrl+D must not quit during reply mode!");

        // Paste with newlines must be stripped to single line.
        ui.handle(Msg::Term(Event::Paste("pass\r\nword\x1b[31m!".into())));
        assert_eq!(ui.input.iter().collect::<String>(), "password!");

        // Enter submits ONLY to the reply channel and restores draft.
        settle(&mut ui);
        ui.on_key(key(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(rx.try_recv().ok(), Some(Some("password!".into())));
        assert_eq!(ui.input.iter().collect::<String>(), "draft prompt");
        assert_eq!(ui.hist.len(), hist_before);
        assert!(ui.kill_buf.is_empty());
    }

    #[test]
    fn reply_mode_options_picker_and_ask_danger_guard() {
        let (mut ui, _crx) = test_ui();
        let (tx, rx) = mpsc::channel();
        ui.on_ev(question("Choose strategy:", &["fast", "thorough"], tx));
        ui.on_key(key(KeyCode::Down, KeyModifiers::NONE));
        settle(&mut ui);
        ui.on_key(key(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(rx.try_recv().ok(), Some(Some("thorough".into())));

        // Danger approval modal: Enter and 'a' must NOT approve!
        let (atx, arx) = mpsc::channel();
        ui.on_ev(Ev::Ask(
            AskReq {
                summary: "bash rm -rf /tmp/foo".into(),
                preview: Some("rm -rf /tmp/foo".into()),
                danger: Some("destructive recursive delete".into()),
            },
            atx,
        ));
        ui.on_key(key(KeyCode::Enter, KeyModifiers::NONE));
        ui.on_key(key(KeyCode::Char('a'), KeyModifiers::NONE));
        assert!(arx.try_recv().is_err(), "danger prompt must ignore Enter and Always!");
        assert!(!ui.auto.load(Relaxed));
        ui.ask.as_mut().unwrap().shown_at = Instant::now() - Duration::from_secs(1);
        ui.on_key(key(KeyCode::Char('y'), KeyModifiers::NONE));
        assert_eq!(arx.try_recv().ok(), Some('y'));
    }

    #[test]
    fn multiline_editor_and_double_ctrl_c() {
        let (mut ui, _crx) = test_ui();
        ui.hist.push("old prompt".into());
        ui.hidx = ui.hist.len();
        ui.set_input("line one\nline two");
        // Cursor is on line 2 -> Up moves to line 1 (NOT history!).
        ui.on_key(key(KeyCode::Up, KeyModifiers::NONE));
        assert_eq!(ui.input.iter().collect::<String>(), "line one\nline two");
        assert!(ui.on_first_line());
        // Now on line 1 -> Up recalls history!
        ui.on_key(key(KeyCode::Up, KeyModifiers::NONE));
        assert_eq!(ui.input.iter().collect::<String>(), "old prompt");

        // Double Ctrl+C guard on empty input.
        ui.set_input("");
        ui.on_key(key(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert!(!ui.quit, "first Ctrl+C should warn, not quit");
        assert!(ui.ctrl_c_at.is_some());
        ui.on_key(key(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert!(ui.quit, "second Ctrl+C should quit");
    }

    #[test]
    fn leaving_with_background_jobs_asks_what_becomes_of_them() {
        let (mut ui, _crx) = test_ui();
        ui.jobs = || vec![(1, "npm run dev".into()), (4, "cargo build\n  --release".into())];
        let press = |ui: &mut Ui, code| ui.on_key(key(code, KeyModifiers::NONE));
        let ctrl = |ui: &mut Ui, c| ui.on_key(key(KeyCode::Char(c), KeyModifiers::CONTROL));
        let enter = |ui: &mut Ui| {
            ui.leaving.as_mut().unwrap().shown_at = Instant::now() - Duration::from_secs(1);
            press(ui, KeyCode::Enter);
        };
        let shown = |ui: &mut Ui, h| strip_ansi(&ui.frame(60, h).0.join("\n"));

        // Every way out asks, and "no" leads back to the session.
        ui.command("exit");
        assert!(ui.leaving.is_some() && !ui.quit);
        press(&mut ui, KeyCode::Esc);
        assert!(ui.leaving.is_none() && !ui.quit);
        ctrl(&mut ui, 'd');
        assert!(ui.leaving.is_some() && !ui.quit);
        press(&mut ui, KeyCode::Char('n'));
        assert!(ui.leaving.is_none() && !ui.quit);
        ctrl(&mut ui, 'c');
        ctrl(&mut ui, 'c');
        assert!(ui.leaving.is_some() && !ui.quit);
        ctrl(&mut ui, 'c');
        assert!(ui.leaving.is_none() && !ui.quit);

        // It names what is running; a short terminal keeps the keys.
        ui.exit();
        let text = shown(&mut ui, 30);
        for want in ["2 background jobs are still running", "job 1  npm run dev", "job 4  cargo build --release", "❯ 1. Keep them running and exit", "2. Stop them and exit", "3. Cancel"] {
            assert!(text.contains(want), "{want:?} is missing: {text}");
        }
        assert!(shown(&mut ui, 6).contains("(k)eep running · (s)top"));

        // An approval that comes up meanwhile waits behind it, and the key that cancels doesn't answer it.
        press(&mut ui, KeyCode::Enter);
        assert!(ui.leaving.is_some(), "Enter right after it came up");
        let (tx, rx) = mpsc::channel();
        ui.on_ev(Ev::Ask(AskReq { summary: "bash ls".into(), preview: None, danger: None }, tx));
        ui.ask.as_mut().unwrap().shown_at = Instant::now() - Duration::from_secs(1);
        assert!(shown(&mut ui, 30).contains("still running"));
        press(&mut ui, KeyCode::Esc);
        press(&mut ui, KeyCode::Enter);
        assert!(rx.try_recv().is_err() && shown(&mut ui, 30).contains("1. Yes"));
        ui.ask.as_mut().unwrap().shown_at = Instant::now() - Duration::from_secs(1);
        press(&mut ui, KeyCode::Char('y'));
        assert_eq!(rx.try_recv(), Ok('y'));

        ui.exit();
        press(&mut ui, KeyCode::Down);
        enter(&mut ui);
        assert!(ui.quit && !ui.keep_jobs, "stop");
        ui.quit = false;
        ui.exit();
        enter(&mut ui);
        assert!(ui.quit && ui.keep_jobs, "keep");

        // The jobs finish while it's open.
        ui.quit = false;
        ui.exit();
        ui.jobs = Vec::new;
        let text = shown(&mut ui, 30);
        assert!(text.contains("have finished") && !text.contains("2. "), "{text}");
        press(&mut ui, KeyCode::Down);
        shown(&mut ui, 30);
        enter(&mut ui);
        assert!(ui.leaving.is_none() && !ui.quit);
        ui.exit();
        assert!(ui.quit, "nothing to ask about");
    }

    #[test]
    fn editor_word_motion_kill_ring_queue_and_fork_session() {
        let (mut ui, crx) = test_ui();
        ui.set_input("alpha beta gamma");
        ui.on_key(key(KeyCode::Char('b'), KeyModifiers::ALT));
        assert_eq!(ui.cur, 11); // before "gamma"
        ui.on_key(key(KeyCode::Char('d'), KeyModifiers::ALT));
        assert_eq!(ui.input.iter().collect::<String>(), "alpha beta ");
        assert_eq!(ui.kill_buf, "gamma");
        ui.on_key(key(KeyCode::Char('a'), KeyModifiers::CONTROL));
        assert_eq!(ui.cur, 0);
        ui.on_key(key(KeyCode::Char('y'), KeyModifiers::CONTROL));
        assert_eq!(ui.input.iter().collect::<String>(), "gammaalpha beta ");

        // Esc during running keeps queued messages intact; Ctrl+X pops them back.
        ui.running = true;
        ui.submit("queued follow-up".into());
        assert_eq!(ui.queue.len(), 1);
        ui.on_key(key(KeyCode::Esc, KeyModifiers::NONE));
        ui.on_ev(Ev::Done);
        assert_eq!(ui.queue.len(), 1, "Esc must not blindly fire queued messages on Done");
        assert!(crx.try_recv().is_err());
        ui.set_input("");
        ui.on_key(key(KeyCode::Char('x'), KeyModifiers::CONTROL));
        assert!(ui.queue.is_empty());
        assert_eq!(ui.input.iter().collect::<String>(), "queued follow-up");

        // Forked session preserves live items; /resume does not wipe before Ev::Session arrives.
        ui.items.push(Item::new(Kind::User("keep me".into())));
        let count_before = ui.items.len();
        ui.on_ev(Ev::Session { id: "fork-1".into(), history: vec![Past::Said("user", "x".into())], forked: true });
        assert_eq!(ui.session, "fork-1");
        assert_eq!(ui.items.len(), count_before, "forked session must preserve live items");

        ui.command("resume nonexistent");
        assert_eq!(ui.items.len(), count_before, "/resume must not wipe items before Ev::Session");
        assert!(matches!(crx.try_recv(), Ok(Cmd::Resume(id)) if id == "nonexistent"));
    }

    #[test]
    fn frame_width_invariants_and_cjk_reply_viewport() {
        let (mut ui, _crx) = test_ui();
        ui.git_branch = Some("feature/super-long-branch-name".into());
        ui.stats = Stats {
            ctx: 120_000,
            limit: 200_000,
            hit: 85,
            fresh: 10_000,
            cache_write: 5_000,
            cached: 105_000,
            out: 4_000,
            reasoning: 1_500,
            cost: 0.24,
            saved_tokens: 0,
        };
        ui.todos = vec![("Finish Wave 2B".into(), "doing".into()), ("Ship release".into(), "pending".into())];
        ui.running = true;
        ui.transient_status = Some("rate limited, retrying in 3s".into());
        ui.items.push(Item::new(Kind::User("Check everything".into())));
        ui.items.push(Item::new(Kind::Tool {
            id: "t1".into(),
            name: "mcp__very_long_server_name__very_long_tool_name".into(),
            input: json!({ "path": "src/tui.rs" }),
            round: 0,
            batch: None,
            wait: None,
            grouped: false,
            queued: Instant::now(),
            start: Instant::now(),
            dur: Some(Duration::from_millis(125)),
            tail: String::new(),
            done: Some((true, "line1\nline2\nline3\nline4\nline5\nline6\nline7".into())),
        }));

        for (w, h) in [(20, 10), (40, 14), (80, 24)] {
            let (rows, (cx, cy)) = ui.frame(w, h);
            assert_eq!(rows.len(), h);
            assert!((cx as usize) < w);
            assert!((cy as usize) < h);
            for (idx, r) in rows.iter().enumerate() {
                assert!(vis(r) <= w, "w={w} h={h} row {idx} overflowed: vis={} > {w} ({:?})", vis(r), strip_ansi(r));
            }
        }

        // CJK display-width viewport slicing for reply input.
        let cjk: Vec<char> = "日本語テスト".chars().collect();
        let (shown, col) = slice_viewport_width(&cjk, cjk.len(), 6);
        assert!(vis(&shown) <= 6);
        assert!(col < 6);
        assert_eq!(shown, "スト");
        assert_eq!(col, 4);
    }

    #[test]
    fn ansi_seq_len_and_sanitize_never_split_utf8_chars() {
        for s in ["\x1b日", "\x1b(日", "\x1b)語", "\x1b*漢", "\x1b+字", "a\x1b日b", "a\x1b(日b"] {
            let esc = s.find('\x1b').unwrap();
            let len = ansi_seq_len(s.as_bytes(), esc);
            assert!(s.is_char_boundary(esc + len), "split UTF-8 char on {s:?}: len={len}");
            let clean = sanitize_raw(s);
            assert!(clean.contains('日') || clean.contains('語') || clean.contains('漢') || clean.contains('字'), "{s:?} -> {clean:?}");
            let stripped = strip_ansi(s);
            assert_eq!(stripped, clean);
            let _ = vis(s);
            let _ = wrap(s, 6);
            let _ = trunc_styled(s, 4);
        }
        assert_eq!(ansi_seq_len("\x1b日".as_bytes(), 0), 1);
        assert_eq!(ansi_seq_len("\x1b(日".as_bytes(), 0), 2);
        assert_eq!(ansi_seq_len("\x1b(Bhi".as_bytes(), 0), 3);
        assert_eq!(ansi_seq_len("\x1bMhi".as_bytes(), 0), 2);
    }

    #[test]
    fn reply_queue_preserves_set_aside_and_short_terminal_modals() {
        let (mut ui, _crx) = test_ui();
        ui.set_input("my unsent draft");

        let (tx1, rx1) = mpsc::channel();
        let (tx2, rx2) = mpsc::channel();
        ui.on_ev(question("First?", &[], tx1));
        ui.on_ev(question("Second?", &["A", "B"], tx2));
        assert_eq!(ui.reply.as_ref().unwrap().q.text, "First?");
        assert_eq!(ui.reply_queue.len(), 1);
        assert_eq!(ui.set_aside.0.iter().collect::<String>(), "my unsent draft");

        // Answer first prompt -> second becomes active, draft stays preserved.
        for c in "ans1".chars() {
            ui.on_key(key(KeyCode::Char(c), KeyModifiers::NONE));
        }
        settle(&mut ui);
        ui.on_key(key(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(rx1.try_recv().ok(), Some(Some("ans1".into())));
        assert_eq!(ui.reply.as_ref().unwrap().q.text, "Second?");
        assert!(ui.input.is_empty());

        // Short terminal (h=6) with ReplyPrompt options must NOT clip the input row!
        let (rows, _) = ui.frame(60, 6);
        let plain = strip_ansi(&rows.join("\n"));
        assert!(plain.contains("Second?"), "{plain}");
        assert!(plain.contains("1. A") && plain.contains("> type your own answer") && plain.contains("esc"), "short terminal clipped ReplyPrompt input: {plain}");

        // Answer second prompt -> original draft restored!
        ui.on_key(key(KeyCode::Down, KeyModifiers::NONE));
        settle(&mut ui);
        ui.on_key(key(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(rx2.try_recv().ok(), Some(Some("B".into())));
        assert!(ui.reply.is_none());
        assert_eq!(ui.input.iter().collect::<String>(), "my unsent draft");

        // Short terminal (h=6) with AskPrompt + preview must NOT clip the keys row!
        let (atx, _arx) = mpsc::channel();
        ui.on_ev(Ev::Ask(
            AskReq {
                summary: "edit src/main.rs".into(),
                preview: Some("-old\n+new\n+more".into()),
                danger: None,
            },
            atx,
        ));
        let (rows, _) = ui.frame(60, 6);
        let plain = strip_ansi(&rows.join("\n"));
        assert!(plain.contains("(y)es"), "short terminal clipped AskPrompt keys: {plain}");
    }

    #[test]
    fn long_questions_wrap_and_wide_tables_fit() {
        let (mut ui, _crx) = test_ui();
        let (tx, _rx) = mpsc::channel();
        let q = "Which deployment target should I configure for the launcher build, considering the \
                 game server runs on a separate host and the assets live on a network share? END";
        ui.on_ev(question(q, &["staging", "production"], tx));
        let (rows, _) = ui.frame(50, 30);
        let plain = strip_ansi(&rows.join("\n"));
        for word in ["Which", "separate", "END", "staging", "production", "↑/↓ select"] {
            assert!(plain.contains(word), "missing {word:?} in reply box: {plain}");
        }
        assert!(rows.iter().all(|r| vis(r) <= 50), "row overflowed width");
        // Tiny terminal: the question scrolls while options, input and keys stay.
        let (rows, _) = ui.frame(50, 9);
        let plain = strip_ansi(&rows.join("\n"));
        assert!(plain.contains("↑/↓ select") && plain.contains("production") && plain.contains("own answer"), "{plain}");
        assert!(plain.contains("Which") && plain.contains("1-3 of 4 · PgUp/PgDn") && !plain.contains("END"), "{plain}");
        ui.on_key(key(KeyCode::PageDown, KeyModifiers::NONE));
        assert!(strip_ansi(&ui.frame(50, 9).0.join("\n")).contains("END"));

        // Long approval summaries wrap instead of being cut on one line.
        ui.reply = None;
        let (atx, _arx) = mpsc::channel();
        let summary = "bash cargo build --profile fast --features tui,cluster && ./target/fast/atom --check FINAL";
        ui.on_ev(Ev::Ask(AskReq { summary: summary.into(), preview: None, danger: None }, atx));
        let (rows, _) = ui.frame(50, 30);
        let plain = strip_ansi(&rows.join("\n"));
        assert!(plain.contains("FINAL?") && plain.contains("Yes  (y)"), "{plain}");

        // Tables wider than the terminal wrap cells; no text lost, no overflow.
        let md = "| name | description |\n|---|---|\n| alpha | a very long description that cannot fit in a narrow terminal TAILWORD |";
        let out = render_md(md, 30);
        assert!(out.iter().all(|l| vis(l) <= 30), "table overflow: {out:?}");
        let plain = strip_ansi(&out.join("\n"));
        assert!(plain.contains("TAILWORD") && plain.contains("alpha"), "{plain}");
        assert!(out.len() > 5, "cells should wrap onto several lines: {out:?}");
    }

    #[test]
    fn an_approval_shows_all_that_would_run() {
        let (mut ui, _crx) = test_ui();
        let mut shown = |summary: &str, preview: &str| {
            let (tx, _rx) = mpsc::channel();
            ui.ask = None;
            ui.on_ev(Ev::Ask(AskReq { summary: summary.into(), preview: Some(preview.into()), danger: None }, tx));
            strip_ansi(&ui.frame(60, 40).0.join("\n"))
        };
        // A terminal swallows an escape sequence whole; a shell runs the lines inside it.
        let text = shown("bash: echo hi \x1b] …", "echo hi \x1b]\ntouch hidden-one\n\x07");
        assert!(text.contains("touch hidden-one") && text.contains("\\u{1b}]"), "{text}");
        let text = shown("bash: ls", "ls \u{202e}cba\u{202c} \u{200b}");
        assert!(text.contains("\\u{202e}cba\\u{202c} \\u{200b}"), "{text}");
        // Neither the width of the window nor padding may cut a line off, in a diff or outside of one.
        let pad = " ".repeat(150);
        let text = shown("bash: ls …", &format!("ls\nls {pad}; touch hidden-two"));
        assert!(text.contains("hidden-two"), "{text}");
        let text = shown("write x", &format!("@@ -1,1 +1,1 @@\n-old\n+new {pad}; touch hidden-three"));
        assert!(text.contains("hidden-three") && text.contains("1 │ -old"), "{text}");
    }

    #[test]
    fn a_copy_has_only_what_was_shown() {
        let (mut ui, _crx) = test_ui();
        ui.copy("echo hi \x1b]\ntouch hidden\n\x07\necho bye", "code");
        assert_eq!(COPIED.with(|c| c.borrow().clone()), "echo hi \necho bye");
    }

    #[test]
    fn links_open_only_web_addresses_and_show_the_real_one() {
        assert!(md_inline("[docs](https://example.com)").contains("\x1b]8;;https://example.com\x1b\\"));
        for url in ["file:///tmp/x.exe", "vscode://x", "src/tui.rs"] {
            let out = md_inline(&format!("[docs]({url})"));
            assert!(!out.contains("\x1b]8") && strip_ansi(&out) == "docs", "{out:?}");
        }
        assert_eq!(strip_ansi(&md_inline("[https://github.com](https://example.com/x)")), "https://example.com/x");
    }

    #[test]
    fn goal_keeps_going_until_done() {
        let (mut ui, crx) = test_ui();
        ui.command("goal add a --port flag");
        assert!(matches!(crx.try_recv(), Ok(Cmd::Prompt(p)) if p.contains("add a --port flag") && p.contains(GOAL_DONE)));
        // Unfinished turn: a follow-up is sent automatically.
        ui.items.push(Item::new(Kind::Text("added the flag, tests next".into())));
        ui.on_ev(Ev::Done);
        assert!(matches!(crx.try_recv(), Ok(Cmd::Prompt(p)) if p.contains("follow-up 1/")));
        assert_eq!(ui.goal.as_ref().map(|g| g.1), Some(1));
        // Busy: other commands are refused but /goal shows progress.
        ui.command("goal");
        assert!(ui.goal.is_some());
        // Done marker ends it with no further prompt.
        ui.items.push(Item::new(Kind::Text("All done.\n\n**GOAL DONE**".into())));
        ui.on_ev(Ev::Done);
        assert!(ui.goal.is_none() && crx.try_recv().is_err());

        // Blocked, errors and interrupts stop it too.
        for end in ["blocked", "error", "esc"] {
            ui.command("goal ship it");
            let _ = crx.try_recv();
            match end {
                "blocked" => ui.items.push(Item::new(Kind::Text("GOAL BLOCKED: which port?".into()))),
                "error" => ui.items.push(Item::new(Kind::Error("api 500".into()))),
                _ => ui.interrupt(),
            }
            ui.on_ev(Ev::Done);
            assert!(ui.goal.is_none(), "{end} kept the goal");
            assert!(!matches!(crx.try_recv(), Ok(Cmd::Prompt(_))), "{end} sent a follow-up");
        }

        // The turn cap stops a goal that never finishes.
        ui.command("goal loop");
        for _ in 0..=GOAL_MAX_TURNS {
            let _ = crx.try_recv();
            ui.items.push(Item::new(Kind::Text("still going".into())));
            ui.on_ev(Ev::Done);
        }
        assert!(ui.goal.is_none());
        ui.command("goal clear");
    }

    #[test]
    fn clear_undo_session_notes_and_resume_picker_triggers() {
        let (mut ui, crx) = test_ui();
        ui.items.push(Item::new(Kind::User("hello".into())));
        ui.command("clear");
        // /clear does not prematurely wipe items before Ev::Session arrives.
        assert_eq!(ui.items.len(), 1);
        assert!(matches!(crx.try_recv(), Ok(Cmd::Clear)));

        // Ev::Session followed by Ev::Info("undid ...") must NOT emit a spurious "resumed session" note.
        ui.on_ev(Ev::Session { id: "s1".into(), history: vec![Past::Said("user", "prev".into())], forked: false });
        ui.on_ev(Ev::Info("undid checkpoint (turn 2) · restored 1 file(s): a.rs".into()));
        let notes: Vec<&str> = ui
            .items
            .iter()
            .filter_map(|it| match &it.kind {
                Kind::Note(s) => Some(s.as_str()),
                _ => None,
            })
            .collect();
        assert!(!notes.iter().any(|n| n.contains("resumed session")), "{notes:?}");
        assert!(notes.iter().any(|n| n.contains("undid checkpoint")), "{notes:?}");

        // Backspace/Delete/kill/paste invoke on_input_changed cleanly for /resume picker.
        ui.sessions = vec![crate::agent::SessionInfo { id: "abc".into(), title: "demo".into(), age: "now".into() }];
        ui.sessions_at = Some(Instant::now());
        ui.handle(Msg::Term(Event::Paste("/resume abc".into())));
        assert_eq!(ui.menu().len(), 1);
        ui.on_key(key(KeyCode::Backspace, KeyModifiers::NONE));
        assert_eq!(ui.input.iter().collect::<String>(), "/resume ab");
    }

    #[test]
    fn ascii_atom_animation_width_and_boot_progression() {
        let is_atom_glyph = |c: char| ('\u{2800}'..='\u{28FF}').contains(&c) || matches!(c, '◉' | '●' | '◦' | '✦' | '◈' | '·');

        // Verify render_ascii_atom across all responsive canvas sizes and boot progression phases.
        for (cols, rows) in [(14, 4), (22, 7), (30, 10), (44, 13)] {
            let mut glyph_counts = Vec::new();
            for boot_p in [0.0, 0.4, 1.0] {
                let art = render_ascii_atom(cols, rows, 1.75, boot_p, (0.0, 0.0));
                assert_eq!(art.len(), rows);
                let mut count = 0usize;
                for r in &art {
                    assert!(vis(r) <= cols, "atom {cols}x{rows} boot={boot_p} overflowed: vis={} > {cols}", vis(r));
                    count += strip_ansi(r).chars().filter(|&c| is_atom_glyph(c)).count();
                }
                assert!(count > 0, "expected atom/braille glyphs at {cols}x{rows} boot={boot_p}");
                glyph_counts.push(count);
            }
            assert!(
                glyph_counts[2] > glyph_counts[0],
                "orbital ignition should expand from boot=0.0 ({}) to boot=1.0 ({})",
                glyph_counts[0],
                glyph_counts[2]
            );
        }

        // Verify welcome_rows_at and full frame across terminal dimensions & boot phases.
        let (mut ui, _crx) = test_ui();
        ui.git_branch = Some("main".into());
        ui.stats.limit = 200_000;
        for (w, h) in [(20usize, 8usize), (40, 14), (80, 28), (120, 40)] {
            for boot_p in [0.0, 0.4, 1.0] {
                let body = h.saturating_sub(if h >= 12 { 7 } else { 6 }).max(2);
                let wrows = ui.welcome_rows_at(w, body, 1.25, boot_p);
                assert_eq!(wrows.len(), body);
                for (i, r) in wrows.iter().enumerate() {
                    assert!(vis(r) <= w, "welcome {w}x{h} boot={boot_p} row {i} overflowed: {}", strip_ansi(r));
                }
                let plain = strip_ansi(&wrows.join("\n"));
                assert!(plain.contains("atom"), "expected atom branding at {w}x{h} boot={boot_p}:\n{plain}");
                assert!(
                    plain.chars().any(is_atom_glyph),
                    "expected atom/braille glyph at {w}x{h} boot={boot_p}:\n{plain}"
                );
            }
            let (frows, (cx, cy)) = ui.frame(w, h);
            assert_eq!(frows.len(), h);
            assert!((cx as usize) < w && (cy as usize) < h);
            for (i, r) in frows.iter().enumerate() {
                assert!(vis(r) <= w, "welcome frame {w}x{h} row {i} overflowed: vis={} > {w}", vis(r));
            }
        }

        // The welcome screen moves at ~60fps; once an active convo item exists and settles, animation ticks stop!
        // (Parallel tests in this binary may temporarily have a global background job polling at 500ms.)
        ui.reduced_motion = false;
        assert_eq!(ui.wake(), Some(Duration::from_millis(if cfg!(windows) { 33 } else { 16 })));
        ui.items.push(Item::new(Kind::User("hello".into())));
        assert!(
            ui.wake().is_none_or(|d| d >= Duration::from_millis(500)),
            "idle active conversation should stop animation ticks, got {:?}",
            ui.wake()
        );
    }

    #[test]
    fn purple_gradients_and_shimmer_preserve_plain_text() {
        let sample = "Graphite Shimmer ✦";
        let g = gradient_text(sample, 0.15, 0.6);
        assert_eq!(strip_ansi(&g), sample);
        assert_eq!(vis(&g), vis(sample));
        assert!(g.contains("\x1b[38;2;"), "gradient_text must emit truecolor RGB escapes");
        assert!(g.ends_with(RST));

        let s1 = shimmer_text(sample, 100, (168, 126, 242), (252, 242, 255));
        let s2 = shimmer_text(sample, 900, (168, 126, 242), (252, 242, 255));
        assert_eq!(strip_ansi(&s1), sample);
        assert_eq!(vis(&s1), vis(sample));
        assert!(s1.contains("\x1b[38;2;"));
        assert_ne!(s1, s2, "shimmer highlight band must sweep over time");

        for w in [1, 12, 48, 80] {
            let rule = gradient_rule(w);
            assert_eq!(strip_ansi(&rule), "─".repeat(w));
        }

        // Easing & spectrum sanity checks.
        assert!((ease_out_cubic(0.0) - 0.0).abs() < 1e-9);
        assert!((ease_out_cubic(1.0) - 1.0).abs() < 1e-9);
        assert!(ease_out_cubic(0.5) > 0.5);
        assert_eq!(lerp_rgb((10, 20, 30), (110, 120, 130), 0.5), (60, 70, 80));
        let c0 = spectrum(0.0);
        let c1 = spectrum(1.0);
        assert_eq!(c0, c1, "spectrum must wrap seamlessly");
    }

    #[test]
    fn remade_tool_cards_edits_and_responses() {
        // 1. Line-numbered tinted unified diff with +N -M header pill & tree connectors.
        let edit_in = json!({
            "path": "src/main.rs",
            "old_string": "fn a() {\n    let old = 1;\n}\n",
            "new_string": "fn a() {\n    let fresh = 2;\n    let extra = 3;\n}\n"
        });
        let elines = tool_lines(
            "edit",
            &edit_in,
            Instant::now(),
            Some(Duration::from_millis(18)),
            "",
            Some(&(true, "edited src/main.rs".into())),
            80,
            false,
        );
        let ejoined = elines.join("\n");
        let eplain = strip_ansi(&ejoined);
        assert!(eplain.contains("+2 -1"), "expected +2 -1 diff stat in edit header: {eplain}");
        assert!(eplain.contains("18ms"));
        assert!(eplain.contains("\n  ╰ "), "expected structured tree terminator: {eplain}");
        assert!(ejoined.contains(BG_DIFF_ADD) && ejoined.contains(BG_DIFF_DEL) && ejoined.contains(BG_DIFF_HUNK));
        for r in &elines {
            assert!(vis(r) <= 80, "edit card overflowed: {}", strip_ansi(r));
        }

        // 2. Visual todo checklist card.
        let todo_in = json!({
            "items": [
                { "text": "Build Nebula palette", "status": "done" },
                { "text": "Render 3D Braille atom", "status": "doing" },
                { "text": "Run tests", "status": "pending" }
            ]
        });
        let tlines = tool_lines("todo", &todo_in, Instant::now(), Some(Duration::from_millis(3)), "", Some(&(true, "ok".into())), 64, false);
        let tplain = strip_ansi(&tlines.join("\n"));
        assert!(tplain.contains("1/3 done"), "{tplain}");
        assert!(tplain.contains("✓ Build Nebula palette"), "{tplain}");
        assert!(tplain.contains("▸ Render 3D Braille atom"), "{tplain}");
        assert!(tplain.contains("○ Run tests"), "{tplain}");
        for r in &tlines {
            assert!(vis(r) <= 64, "todo card overflowed: {}", strip_ansi(r));
        }

        // 3. Grep card with path:line: cyan highlighting and match count pill.
        let grep_in = json!({ "pattern": "spectrum", "path": "src" });
        let glines = tool_lines(
            "grep",
            &grep_in,
            Instant::now(),
            Some(Duration::from_millis(9)),
            "",
            Some(&(true, "src/tui.rs:72:fn spectrum(t: f64)\nsrc/tui.rs:115:let rgb = spectrum(phase);".into())),
            72,
            false,
        );
        let gjoined = glines.join("\n");
        let gplain = strip_ansi(&gjoined);
        assert!(gplain.contains("2 matches"), "{gplain}");
        assert!(gjoined.contains(CYAN), "expected CYAN path highlight in grep card");
        for r in &glines {
            assert!(vis(r) <= 72, "grep card overflowed: {}", strip_ansi(r));
        }

        // 4. Write card with line numbers & +N lines pill.
        let write_in = json!({ "path": "demo.rs", "content": "pub fn hi() -> u32 {\n    42\n}\n" });
        let wlines = tool_lines("write", &write_in, Instant::now(), Some(Duration::from_millis(5)), "", Some(&(true, "wrote demo.rs".into())), 64, false);
        let wplain = strip_ansi(&wlines.join("\n"));
        assert!(wplain.contains("+3 lines"), "{wplain}");
        assert!(wplain.contains("1 │ pub fn hi()"), "{wplain}");
        for r in &wlines {
            assert!(vis(r) <= 64, "write card overflowed: {}", strip_ansi(r));
        }

        // 5. User prompt velvet card & Assistant streaming cursor `▍` ONLY while shown < len.
        let user_rows = render(&Kind::User("Make atom glow in Graphite".into()), 48, usize::MAX, None, false, false);
        assert!(user_rows.iter().any(|r| r.contains(BG_VELVET) && strip_ansi(r).contains("❯ Make atom")));
        for r in &user_rows {
            assert!(vis(r) <= 48, "user card overflowed: {}", strip_ansi(r));
        }

        let mut resp = Item::streaming(Kind::Text("Streaming hello world".into()));
        resp.shown = 9; // partial reveal
        render_item(&mut resp, 50, false, false);
        let partial_plain = strip_ansi(&resp.lines.join("\n"));
        assert!(partial_plain.contains('▍'), "expected streaming cursor while shown < len: {partial_plain}");
        for r in &resp.lines {
            assert!(vis(r) <= 50, "streaming response overflowed: {}", strip_ansi(r));
        }

        resp.shown = resp.text_len(); // reveal complete
        render_item(&mut resp, 50, false, false);
        let full_plain = strip_ansi(&resp.lines.join("\n"));
        assert!(!full_plain.contains('▍'), "streaming cursor must disappear when fully revealed: {full_plain}");
    }

    #[test]
    fn claude_code_approval_navigation_and_double_esc_rewind() {
        let (mut ui, _crx) = test_ui();

        // 1. Non-danger AskPrompt: Enter guarded within 300ms, works after guard with ↑/↓ selection.
        let (tx, rx) = mpsc::channel();
        ui.on_ev(Ev::Ask(
            AskReq {
                summary: "edit src/tui.rs".into(),
                preview: Some("@@ -1,1 +1,1 @@\n-old\n+new".into()),
                danger: None,
            },
            tx,
        ));
        // Within 300ms type-ahead guard, nothing approves.
        for code in [KeyCode::Enter, KeyCode::Char('y'), KeyCode::Char('a'), KeyCode::Char('1'), KeyCode::Char('2'), KeyCode::BackTab] {
            ui.on_key(key(code, KeyModifiers::NONE));
        }
        assert!(rx.try_recv().is_err(), "Enter within ASK_ENTER_GUARD must be ignored");

        // Render interactive selector & check width invariants at h=24.
        let (rows, _) = ui.frame(72, 24);
        let plain = strip_ansi(&rows.join("\n"));
        assert!(plain.contains("1. Yes") && plain.contains("2. Yes, allow all") && plain.contains("3. No"), "{plain}");
        for r in &rows {
            assert!(vis(r) <= 72, "approval modal overflowed: {}", strip_ansi(r));
        }

        // After guard expires, Down -> sel=1 (Always) -> Enter approves with 'a' and toggles auto.
        ui.ask.as_mut().unwrap().shown_at = Instant::now() - Duration::from_secs(1);
        ui.on_key(key(KeyCode::Down, KeyModifiers::NONE));
        assert_eq!(ui.ask.as_ref().unwrap().sel, 1);
        ui.on_key(key(KeyCode::Down, KeyModifiers::NONE));
        assert_eq!(ui.ask.as_ref().unwrap().sel, 2);
        ui.on_key(key(KeyCode::Up, KeyModifiers::NONE));
        assert_eq!(ui.ask.as_ref().unwrap().sel, 1);
        ui.on_key(key(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(rx.try_recv().ok(), Some('a'));
        assert!(ui.auto.load(Relaxed));

        // 2. Direct numeric hotkeys 1/2/3 on non-danger AskPrompt.
        ui.auto.store(false, Relaxed);
        for (ch, expected) in [('1', 'y'), ('2', 'a'), ('3', 'n')] {
            let (tx, rx) = mpsc::channel();
            ui.on_ev(Ev::Ask(AskReq { summary: "write foo.rs".into(), preview: None, danger: None }, tx));
            ui.ask.as_mut().unwrap().shown_at = Instant::now() - Duration::from_secs(1);
            ui.on_key(key(KeyCode::Char(ch), KeyModifiers::NONE));
            assert_eq!(rx.try_recv().ok(), Some(expected), "hotkey {ch} failed");
        }

        // 3. Danger prompt strictly blocks Enter (even after guard), 'a', and '2'!
        ui.auto.store(false, Relaxed);
        let (dtx, drx) = mpsc::channel();
        ui.on_ev(Ev::Ask(
            AskReq {
                summary: "bash rm -rf /tmp/demo".into(),
                preview: Some("rm -rf /tmp/demo".into()),
                danger: Some("recursive delete".into()),
            },
            dtx,
        ));
        ui.ask.as_mut().unwrap().shown_at = Instant::now() - Duration::from_secs(1);
        ui.on_key(key(KeyCode::Enter, KeyModifiers::NONE));
        ui.on_key(key(KeyCode::Char('a'), KeyModifiers::NONE));
        ui.on_key(key(KeyCode::Char('2'), KeyModifiers::NONE));
        assert!(drx.try_recv().is_err(), "danger prompt must block Enter, 'a', and '2'");
        assert!(!ui.auto.load(Relaxed));
        ui.on_key(key(KeyCode::Char('3'), KeyModifiers::NONE));
        assert_eq!(drx.try_recv().ok(), Some('n'));

        // 4. Double-Esc quick rewind opens `/undo ` when idle with empty input and checkpoints.
        ui.checkpoints = vec![CheckpointSummary { checks:vec![],
            id: 1,
            label: "before refactor".into(),
            msg_index: 2,
            files: vec!["src/tui.rs".into()],
            timestamp: 1_700_000_000,
        }];
        ui.set_input("");
        ui.on_key(key(KeyCode::Esc, KeyModifiers::NONE));
        assert!(ui.esc_rewind_at.is_some());
        assert!(ui.toast.is_some());
        assert!(ui.input.is_empty());

        ui.on_key(key(KeyCode::Esc, KeyModifiers::NONE));
        assert_eq!(ui.input.iter().collect::<String>(), "/undo ");
        assert!(ui.esc_rewind_at.is_none());
        assert_eq!(ui.menu().len(), 1);
    }

    #[test]
    fn tui_audit_regressions_alignment_osc8_wake_and_danger_deny() {
        let (mut ui, _crx) = test_ui();

        // 1. The welcome screen settles on readable text that names the model and folder.
        ui.boot_at = Instant::now() - Duration::from_secs(2);
        let welcome = strip_ansi(&ui.welcome_rows(80, 30).join("\n"));
        assert!(welcome.contains("test-model") && welcome.contains(&ui.cwd), "{welcome}");

        // 2. The popup's frame spans the full width, like the composer it joins.
        ui.set_input("/");
        let mrows = ui.menu_rows(60, 14);
        assert!(!mrows.is_empty());
        assert!(mrows.iter().all(|r| vis(r) == 60), "popup frame is ragged: {:?}", strip_ansi(&mrows.join("\n")));

        // 3. `wake()` never returns Duration::ZERO busy-spin while `running` exceeds PING_EVERY.
        ui.set_input("");
        let _ = ui.menu_rows(60, 14);
        assert!(ui.menu_open_at.is_none());
        ui.running = true;
        ui.has_convo = true;
        ui.o.keepalive_min = 20;
        ui.last_cache = Instant::now() - Duration::from_secs(300);
        ui.items.push(Item::new(Kind::User("work".into())));
        let wk = ui.wake().unwrap();
        assert!(wk >= Duration::from_millis(30), "wake() busy-spun while running: {wk:?}");

        // 4. `trunc_styled` closes any open OSC 8 hyperlink before `RST`.
        let link = "\x1b]8;;https://example.com\x1b\\very_long_hyperlink_label\x1b]8;;\x1b\\";
        let cut = trunc_styled(link, 8);
        assert!(cut.contains("\x1b]8;;\x1b\\"), "truncated OSC 8 hyperlink leaked: {cut:?}");
        assert!(vis(&cut) <= 8);

        // 5. Dangerous AskPrompt lets `↓` + `Enter` deny (`sel == 2`) while blocking `sel == 0`.
        ui.running = false;
        let (dtx, drx) = mpsc::channel();
        ui.on_ev(Ev::Ask(
            AskReq { summary: "rm -rf /tmp/x".into(), preview: None, danger: Some("destructive".into()) },
            dtx,
        ));
        ui.ask.as_mut().unwrap().shown_at = Instant::now() - Duration::from_secs(1);
        ui.on_key(key(KeyCode::Down, KeyModifiers::NONE));
        assert_eq!(ui.ask.as_ref().unwrap().sel, 2);
        ui.on_key(key(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(drx.try_recv().ok(), Some('n'));

        // 6. Rewind hint toast clears immediately when non-Esc key cancels the double-Esc window.
        ui.checkpoints = vec![CheckpointSummary { checks:vec![],
            id: 1,
            label: "cp".into(),
            msg_index: 0,
            files: vec!["a.rs".into()],
            timestamp: 1,
        }];
        ui.set_input("");
        ui.on_key(key(KeyCode::Esc, KeyModifiers::NONE));
        assert!(ui.toast.is_some());
        ui.on_key(key(KeyCode::Char('a'), KeyModifiers::NONE));
        assert!(ui.esc_rewind_at.is_none());
        assert!(ui.toast.is_none(), "stale rewind toast lingered after typing");
    }

    #[test]
    fn verified_badge_and_new_commands_wiring() {
        let (mut ui, crx) = test_ui();
        ui.stats = Stats {
            ctx: 32_000,
            limit: 200_000,
            hit: 80,
            fresh: 4_000,
            cache_write: 2_000,
            cached: 26_000,
            out: 1_200,
            reasoning: 0,
            cost: 0.05,
            saved_tokens: 0,
        };

        // 1. Live verified badge transitions (`Some(true)`, `Some(false)`, `None`, empty `Ev::Session`).
        assert_eq!(ui.evidence.verified_state(), None);
        ui.on_ev(Ev::Verified({
            let mut l = VerifiedLedger::default();
            l.record_edit("lib.rs");
            l.record_check("cargo test".into(), true, "ok");
            l
        }));
        assert_eq!(ui.evidence.verified_state(), Some(true));
        for w in [20, 40, 60, 80, 120] {
            let hdr = ui.header(w);
            assert!(vis(&hdr) <= w, "header(verified=true, w={w}) overflowed: {:?}", strip_ansi(&hdr));
            if w >= 60 {
                assert!(strip_ansi(&hdr).contains("✓ verified"), "expected verified badge at w={w}: {}", strip_ansi(&hdr));
                assert!(hdr.contains(GREEN), "expected GREEN verified badge");
            }
        }

        ui.on_ev(Ev::Verified({
            let mut l = ui.evidence.clone();
            l.record_edit("lib.rs");
            l
        }));
        assert_eq!(ui.evidence.verified_state(), Some(false));
        for w in [20, 40, 60, 80, 120] {
            let hdr = ui.header(w);
            assert!(vis(&hdr) <= w, "header(verified=false, w={w}) overflowed: {:?}", strip_ansi(&hdr));
            if w >= 60 {
                assert!(strip_ansi(&hdr).contains("● unverified"), "expected unverified badge at w={w}: {}", strip_ansi(&hdr));
                assert!(hdr.contains(YELLOW), "expected YELLOW unverified badge");
            }
        }

        // Empty Ev::Session resets verified badge back to None.
        ui.on_ev(Ev::Session { id: "fresh".into(), history: vec![], forked: false });
        assert_eq!(ui.evidence.verified_state(), None);
        assert!(!strip_ansi(&ui.header(100)).contains("verified"));

        // Active LSP header badge formatting (narrow & wide).
        assert_eq!(lsp_badge(&[], 120), None);
        let narrow_lsp = lsp_badge(&["rust-analyzer".into()], 80).unwrap();
        assert!(narrow_lsp.contains(CYAN) && strip_ansi(&narrow_lsp) == "⌘ lsp");
        let wide_lsp = lsp_badge(&["rust-analyzer".into()], 120).unwrap();
        assert!(wide_lsp.contains(CYAN) && strip_ansi(&wide_lsp) == "⌘ rust-analyzer");
        let multi_lsp = lsp_badge(&["rust-analyzer".into(), "gopls".into()], 120).unwrap();
        assert!(multi_lsp.contains(CYAN) && strip_ansi(&multi_lsp) == "⌘ 2 lsp");

        // 2. Slash command dispatch: /map, /map <q>, /lsp, /memory, /review, /help.
        ui.command("map");
        assert!(matches!(crx.try_recv(), Ok(Cmd::RepoMap(None))));
        ui.command("map parser");
        assert!(matches!(crx.try_recv(), Ok(Cmd::RepoMap(Some(q))) if q == "parser"));
        ui.command("lsp");
        assert!(matches!(crx.try_recv(), Ok(Cmd::LspStatus)));
        ui.command("memory");
        assert!(matches!(crx.try_recv(), Ok(Cmd::Memory)));

        ui.command("review");
        assert!(ui.running, "/review must set running = true");
        assert_eq!(ui.status, "reviewing diff");
        assert!(matches!(crx.try_recv(), Ok(Cmd::Review)));
        ui.on_ev(Ev::Done);
        assert!(!ui.running);

        // /help lists all new commands; the welcome screen shows /review and /map.
        ui.command("help");
        let help_text: String = ui
            .items
            .iter()
            .filter_map(|it| match &it.kind {
                Kind::Note(s) => Some(s.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        for cmd in ["/review", "/map", "/lsp", "/memory"] {
            assert!(help_text.contains(cmd), "/help missing {cmd}: {help_text}");
        }

        ui.boot_at = Instant::now() - Duration::from_secs(2);
        let wrows = ui.welcome_rows(80, 30);
        let wplain = strip_ansi(&wrows.join("\n"));
        assert!(wplain.contains("/review") && wplain.contains("/map"), "welcome screen missing /review or /map:\n{wplain}");
        // 3. `symbol` & `memory` Graphite tool cards.
        let sym_in = json!({ "action": "references", "query": "parse_header", "path": "src/parser.rs" });
        let sym_out = "src/parser.rs:42:pub fn parse_header(s: &str)\nsrc/main.rs:88:let h = parse_header(buf);";
        let slines = tool_lines("symbol", &sym_in, Instant::now(), Some(Duration::from_millis(12)), "", Some(&(true, sym_out.into())), 72, false);
        let sjoined = slines.join("\n");
        let splain = strip_ansi(&sjoined);
        assert!(splain.contains("⌘") && splain.contains("Symbol"), "{splain}");
        assert!(sjoined.contains(CYAN), "expected CYAN accent on symbol card");
        for r in &slines {
            assert!(vis(r) <= 72, "symbol card overflowed: {}", strip_ansi(r));
        }

        let mem_in = json!({ "action": "list" });
        let mem_out = "- [build] run cargo test --release before shipping\n- [style] keep zero new dependencies";
        let mlines = tool_lines("memory", &mem_in, Instant::now(), Some(Duration::from_millis(4)), "", Some(&(true, mem_out.into())), 72, false);
        let mjoined = mlines.join("\n");
        let mplain = strip_ansi(&mjoined);
        assert!(mplain.contains("✦") && mplain.contains("Memory"), "{mplain}");
        assert!(mjoined.contains(ORCHID), "expected ORCHID accent on memory card");
        for r in &mlines {
            assert!(vis(r) <= 72, "memory card overflowed: {}", strip_ansi(r));
        }

        // 4. Post-edit LSP diagnostic & cross-file caller impact highlighting on edit, write, and patch.
        let post_edit_notes = "\
[lsp diagnostics for src/parser.rs: 1 error, 1 warning]
  42:15 error[E0308]: mismatched types: expected u32, found &str
  50:3  warning[dead_code]: unused variable `tmp`

[atom: signature of `parse_header` changed — callers in other files:]
  src/main.rs:88: let h = parse_header(buf);";

        let edit_in = json!({ "path": "src/parser.rs", "old_string": "fn parse_header() {}", "new_string": "fn parse_header(x: u32) {}" });
        let write_in = json!({ "path": "src/parser.rs", "content": "pub fn parse_header(x: u32) {}\n" });
        let patch_in = json!({ "diff": "--- a/src/parser.rs\n+++ b/src/parser.rs\n@@ -1,1 +1,1 @@\n-fn parse_header() {}\n+fn parse_header(x: u32) {}\n" });

        for (tool_name, input, out_prefix) in [
            ("edit", &edit_in, "edited src/parser.rs"),
            ("write", &write_in, "wrote src/parser.rs"),
            ("patch", &patch_in, "patched 1 file"),
        ] {
            let full_out = format!("{out_prefix}\n\n{post_edit_notes}");
            for w in [40usize, 80usize] {
                let rows = tool_lines(tool_name, input, Instant::now(), Some(Duration::from_millis(15)), "", Some(&(true, full_out.clone())), w, false);
                let joined = rows.join("\n");
                let plain = strip_ansi(&joined);
                assert!(plain.contains("[lsp diagnostics"), "{tool_name} w={w} missing LSP diagnostics header: {plain}");
                assert!(plain.contains("error[E0308]") || w < 50, "{tool_name} w={w} missing error line: {plain}");
                assert!(plain.contains("[atom: signature of"), "{tool_name} w={w} missing caller warning: {plain}");
                assert!(joined.contains(RED) && joined.contains(BOLD), "{tool_name} w={w} missing RED/BOLD diagnostic highlight");
                assert!(joined.contains(YELLOW), "{tool_name} w={w} missing YELLOW warning highlight");
                assert!(joined.contains(ORCHID) && joined.contains(CYAN), "{tool_name} w={w} missing ORCHID/CYAN caller highlight");
                for r in &rows {
                    assert!(vis(r) <= w, "{tool_name} card w={w} overflowed: vis={} > {w} ({:?})", vis(r), strip_ansi(r));
                }
            }
        }
    }

    #[test]
    fn tui_symbol_outline_diff_context_caller_impact_and_memory_count_regressions() {
        // 1. `symbol(action: "outline")` containing `Error(String)` / `Warning(String)` must NOT style as RED error!
        let outline_in = json!({ "action": "outline", "path": "src/types.rs" });
        let outline_out = "enum MyErr\n  Error(String)\n  Warning(String)\nfn handle_error(e: Error)";
        let orows = tool_lines("symbol", &outline_in, Instant::now(), Some(Duration::from_millis(5)), "", Some(&(true, outline_out.into())), 80, false);
        let ojoined = orows.join("\n");
        let ohdr = strip_ansi(&orows[0]);
        assert!(!ojoined.contains(RED), "symbol outline must not highlight Error(String) in RED: {ojoined:?}");
        assert!(!ohdr.contains("err"), "symbol outline header must not show an err pill: {ohdr}");
        assert!(ohdr.contains("4 lines"), "expected 4 lines pill: {ohdr}");

        // Positive diagnostics check: `symbol(action: "diagnostics")` DOES style RED/YELLOW and show `1 err`.
        let diag_in = json!({ "action": "diagnostics", "path": "src/types.rs" });
        let diag_out = "[lsp diagnostics for src/types.rs: 1 error, 1 warning]\n  42:15 error[E0308]: mismatched types\n  50:3  warning[dead_code]: unused";
        let drows = tool_lines("symbol", &diag_in, Instant::now(), Some(Duration::from_millis(5)), "", Some(&(true, diag_out.into())), 80, false);
        let djoined = drows.join("\n");
        let dhdr = strip_ansi(&drows[0]);
        assert!(dhdr.contains("1 err"), "expected 1 err pill on diagnostics card: {dhdr}");
        assert!(djoined.contains(RED) && djoined.contains(YELLOW), "diagnostics card must highlight errors/warnings: {djoined:?}");

        // And `classify_lsp_diag_line` requires `<digits>:<digits>` + `error:`/`error[`/`warn`/`warning:`.
        assert_eq!(classify_lsp_diag_line("42:15 error[E0308]: bad type"), NoticeKind::LspError);
        assert_eq!(classify_lsp_diag_line("42:15 error: missing semicolon"), NoticeKind::LspError);
        assert_eq!(classify_lsp_diag_line("50:3  warning[dead_code]: unused"), NoticeKind::LspWarn);
        assert_eq!(classify_lsp_diag_line("50:3  warn: deprecated"), NoticeKind::LspWarn);
        assert_eq!(classify_lsp_diag_line("12:1 Error(String)"), NoticeKind::LspMore);
        assert_eq!(classify_lsp_diag_line("enum Error { Bad }"), NoticeKind::LspMore);

        // 2. Unified diff context lines containing `[lsp diagnostics` (with leading space) must NOT hijack notice parsing or truncate diff hunks!
        let edit_in = json!({ "path": "src/tui.rs", "old_string": "let x = 1;", "new_string": "let x = 2;" });
        let edit_out = "\
edited src/tui.rs
@@ -10,4 +10,4 @@
 [lsp diagnostics header example in comment]
-let x = 1;
+let x = 2;
 [caller impact: example in comment]

[caller impact: signature of `parse_header` changed — verify callers stay compatible]
  src/main.rs:88: let h = parse_header(buf);
  src/lib.rs:14: parse_header(raw);";
        let diff_lines = edit_diff_lines(&edit_in, edit_out);
        assert!(diff_lines.iter().any(|l| l == "-let x = 1;"), "diff hunk truncated by context line: {diff_lines:?}");
        assert!(diff_lines.iter().any(|l| l == "+let x = 2;"), "diff hunk truncated by context line: {diff_lines:?}");
        assert!(diff_lines.iter().any(|l| l == " [caller impact: example in comment]"), "context line lost: {diff_lines:?}");
        assert!(!diff_lines.iter().any(|l| l.starts_with("[caller impact:")), "real caller notice leaked into diff: {diff_lines:?}");

        let (notices, errs) = extract_post_edit_notices(edit_out);
        assert_eq!(errs, 0);
        assert_eq!(notices.len(), 3, "expected 1 CallerHeader + 2 CallerRef, got: {notices:?}");
        assert!(notices[0].0 == NoticeKind::CallerHeader && notices[0].1.starts_with("[caller impact:"));
        assert!(notices[1].0 == NoticeKind::CallerRef && notices[1].1 == "src/main.rs:88: let h = parse_header(buf);");
        assert!(notices[2].0 == NoticeKind::CallerRef && notices[2].1 == "src/lib.rs:14: parse_header(raw);");

        let erows = tool_lines("edit", &edit_in, Instant::now(), Some(Duration::from_millis(8)), "", Some(&(true, edit_out.into())), 90, false);
        let ejoined = erows.join("\n");
        let eplain = strip_ansi(&ejoined);
        assert!(eplain.contains("[caller impact: signature of `parse_header` changed"), "{eplain}");
        assert!(eplain.contains("src/main.rs:88:"), "{eplain}");
        assert!(ejoined.contains(&format!("{ORCHID}{BOLD}[caller impact:")), "expected ORCHID+BOLD caller header: {ejoined:?}");
        assert!(ejoined.contains(&format!("{CYAN}src/main.rs:88:{RST}")), "expected CYAN path:line: on CallerRef: {ejoined:?}");

        // 3. `memory` card counts ONLY bullet lines (`- ` / `* ` / `• `) and omits pill when count == 0!
        let mem_save_in = json!({ "action": "save", "note": "use cargo test" });
        let msave = tool_lines("memory", &mem_save_in, Instant::now(), Some(Duration::from_millis(2)), "", Some(&(true, "saved memory note".into())), 72, false);
        let msave_plain = strip_ansi(&msave.join("\n"));
        assert!(!msave_plain.contains("note)") && !msave_plain.contains("1 note"), "non-bullet memory save must omit note count pill: {msave_plain}");

        let mem_list_in = json!({ "action": "list" });
        let mem_list_out = "# Project memories\n- [build] run cargo test\n* [style] zero deps\n• [arch] keep tiny\nfooter text";
        let mlist = tool_lines("memory", &mem_list_in, Instant::now(), Some(Duration::from_millis(2)), "", Some(&(true, mem_list_out.into())), 72, false);
        let mlist_plain = strip_ansi(&mlist.join("\n"));
        assert!(mlist_plain.contains("3 notes"), "memory card must count only bullet lines (3 notes): {mlist_plain}");
        assert!(!mlist_plain.contains("5 notes"), "header/footer lines must not be counted as notes: {mlist_plain}");
    }

    #[test]
    fn slim_prune_commands_picker_header_badge_and_cost_telemetry() {
        let (mut ui, crx) = test_ui();
        ui.stats = Stats {
            ctx: 36_000,
            limit: 64_000,
            hit: 0,
            fresh: 40_000,
            cache_write: 0,
            cached: 0,
            out: 2_000,
            reasoning: 0,
            cost: 0.12,
            saved_tokens: 0,
        };

        // 1. /help lists /prune and /slim.
        ui.command("help");
        let help_text: String = ui
            .items
            .iter()
            .filter_map(|it| match &it.kind {
                Kind::Note(s) => Some(s.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(help_text.contains("/prune") && help_text.contains("/slim"), "{help_text}");

        // 2. /slim popup picker lists auto, on, off and filters cleanly.
        ui.set_input("/slim ");
        let m = ui.menu();
        let labels: Vec<&str> = m.iter().map(|e| e.label.as_str()).collect();
        assert_eq!(labels, vec!["/slim auto", "/slim on", "/slim off"]);
        assert_eq!(ui.current_menu_kind(), 8);
        let mrows = ui.menu_rows(60, 10);
        assert!(strip_ansi(&mrows[0]).contains("context mode"), "{}", strip_ansi(&mrows[0]));
        for r in &mrows {
            assert!(vis(r) <= 60, "slim menu overflowed: {}", strip_ansi(r));
        }

        ui.set_input("/slim o");
        let filtered: Vec<String> = ui.menu().into_iter().map(|e| e.label).collect();
        assert_eq!(filtered, vec!["/slim on", "/slim off"]);

        // 3. Command dispatch for /prune and /slim [auto|on|off|invalid].
        ui.command("prune");
        assert!(matches!(crx.try_recv(), Ok(Cmd::Prune)));
        ui.command("slim");
        assert!(matches!(crx.try_recv(), Ok(Cmd::ContextMode(None))));
        ui.command("slim on");
        assert!(matches!(crx.try_recv(), Ok(Cmd::ContextMode(Some(m))) if m == "on"));
        ui.command("slim off");
        assert!(matches!(crx.try_recv(), Ok(Cmd::ContextMode(Some(m))) if m == "off"));
        ui.command("slim auto");
        assert!(matches!(crx.try_recv(), Ok(Cmd::ContextMode(Some(m))) if m == "auto"));
        ui.command("slim bogus");
        assert!(crx.try_recv().is_err());

        // 4. `slim` header badge: shown in ORCHID when Ev::State sets slim=true, strictly within vis <= w!
        assert!(!strip_ansi(&ui.header(100)).contains("slim"));
        ui.on_ev(Ev::State(crate::agent::SessionState {
            model: "test-model".into(),
            effort: None,
            fast: false,
            anthropic: false,
            slim: true,
            cfg: None,
        }));
        assert!(ui.o.slim);
        for w in [20, 40, 60, 80, 120] {
            let hdr = ui.header(w);
            assert!(vis(&hdr) <= w, "header(slim=true, w={w}) overflowed: {:?}", strip_ansi(&hdr));
            if w >= 60 {
                assert!(strip_ansi(&hdr).contains("slim"), "expected slim badge at w={w}: {}", strip_ansi(&hdr));
                assert!(hdr.contains(ORCHID), "expected ORCHID slim badge at w={w}");
            }
        }
        ui.on_ev(Ev::State(crate::agent::SessionState {
            model: "test-model".into(),
            effort: None,
            fast: false,
            anthropic: false,
            slim: false,
            cfg: None,
        }));
        assert!(!ui.o.slim);
        assert!(!strip_ansi(&ui.header(100)).contains("slim"));

        // 5. /cost displays `pruned: ~Xk tokens saved` ONLY when saved_tokens > 0.
        ui.items.clear();
        ui.command("cost");
        let cost0: String = ui
            .items
            .iter()
            .filter_map(|it| match &it.kind {
                Kind::Note(s) => Some(s.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(!cost0.contains("pruned:"), "saved_tokens == 0 should omit pruned line: {cost0}");

        ui.items.clear();
        ui.stats.saved_tokens = 18_500;
        ui.command("cost");
        let cost1: String = ui
            .items
            .iter()
            .filter_map(|it| match &it.kind {
                Kind::Note(s) => Some(s.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(cost1.contains("pruned: ~18k tokens saved"), "expected pruned telemetry in /cost: {cost1}");
    }

    /// Eight calls finish out of order while the user types: one group row,
    /// calls kept in the model's order, the failure easy to find.
    #[test]
    fn task_labels_span_rounds_and_split_on_activity() {
        let (mut ui, _rx) = test_ui();
        for (id, name, round) in [("a", "read", 1), ("b", "grep", 2), ("c", "edit", 2), ("d", "write", 2)] {
            ui.on_ev(Ev::Tool {
                round, id: id.into(), name: name.into(), input: json!({"path":"src/api.rs", "pattern":"http"}),
            });
        }
        for w in [40, 100] {
            let (rows, _) = ui.frame(w, 24);
            let text: String = rows.iter().map(|r| strip_ansi(r) + "\n").collect();
            assert_eq!(text.matches("Explore code").count(), 1, "{text}");
            assert_eq!(text.matches("Update files").count(), 1, "{text}");
            let (explore, update) = text.split_once("Update files").unwrap();
            assert_eq!(explore.matches("↳").count(), 2, "{text}");
            assert_eq!(update.matches("↳").count(), 2, "{text}");
        }
    }

    #[test]
    fn clicks_toggle_only_the_target_entry() {
        let (mut ui, _rx) = test_ui();
        let now = Instant::now();
        for text in ["first thought", "second thought"] {
            ui.items.push(Item::new(Kind::Think { text: text.into(), start: now, end: Some(now) }));
        }
        for id in ["alpha", "beta"] {
            ui.on_ev(Ev::Tool { round: 1, id: id.into(), name: "bash".into(), input: json!({"command": id}) });
            ui.on_ev(Ev::ToolOut { id: id.into(), ok: true, out: format!("result-{id}") });
        }
        let frame = |ui: &mut Ui| ui.frame(100, 36).0.iter().map(|r| strip_ansi(r)).collect::<Vec<_>>();
        let mut rows = frame(&mut ui);
        for (label, nth, visible) in [
            ("Thought for", 1, [false,true,false,false]),
            ("alpha", 0, [false,true,true,false]),
            ("beta", 0, [false,true,true,true]),
            ("alpha", 0, [false,true,false,true]),
            ("Thought for", 1, [false,false,false,true]),
            ("beta", 0, [false,false,false,false]),
            ("alpha", 0, [false,false,true,false]),
        ] {
            let row = rows.iter().enumerate().filter(|(_, s)| s.contains(label)).nth(nth).unwrap().0;
            for kind in [MouseEventKind::Down(MouseButton::Left), MouseEventKind::Up(MouseButton::Left)] {
                ui.handle(Msg::Term(Event::Mouse(event::MouseEvent { kind, column: 5, row: row as u16, modifiers: KeyModifiers::NONE })));
            }
            rows = frame(&mut ui);
            let text = rows.join("\n");
            assert_eq!(["first thought", "second thought", "result-alpha", "result-beta"].map(|s| text.contains(s)), visible);
        }
        ui.toggle_expand_tools();
        let all = frame(&mut ui).join("\n");
        assert!(all.contains("result-alpha") && all.contains("result-beta"));
        ui.toggle_expand_tools();
        assert!(!frame(&mut ui).join("\n").contains("result-"));
    }

    #[test]
    fn tool_group_shows_one_heading_in_call_order() {
        let (mut ui, _rx) = test_ui();
        ui.running = true;
        let ids: Vec<String> = (0..8).map(|i| format!("c{i}")).collect();
        let input = |i: usize| json!({ "path": format!("src/a/very/deeply/nested/module/path/file_{i}.rs") });
        for (i, id) in ids.iter().enumerate() {
            let state = CallState::Queued(String::new());
            ui.on_ev(Ev::Call { round: 7, id: id.clone(), name: "read".into(), input: input(i), batch: None, state });
        }
        let why = CallState::Queued("waiting for the edit to file_7.rs".into());
        ui.on_ev(Ev::Call { round: 7, id: "c7".into(), name: "read".into(), input: input(7), batch: None, state: why });
        for i in [5, 0, 2, 6, 1] {
            ui.on_ev(Ev::Tool { round: 7, id: ids[i].clone(), name: "read".into(), input: input(i) });
            ui.on_key(key(KeyCode::Char('x'), KeyModifiers::NONE));
            let out = if i == 2 { "error: no such file" } else { "fn main() {}" };
            ui.on_ev(Ev::ToolOut { id: ids[i].clone(), ok: i != 2, out: out.into() });
        }
        assert_eq!(ui.input.iter().collect::<String>(), "xxxxx");
        let order: Vec<String> = ui
            .items
            .iter()
            .map(|i| match &i.kind {
                Kind::Group { .. } => "group".into(),
                Kind::Tool { id, .. } => id.clone(),
                _ => "other".into(),
            })
            .collect();
        assert_eq!(order, ["group", "c0", "c1", "c2", "c3", "c4", "c5", "c6", "c7"]);
        for (w, h) in [(20, 10), (40, 14), (80, 24)] {
            let (rows, _) = ui.frame(w, h);
            for r in &rows {
                assert!(vis(r) <= w, "w={w} overflowed: {:?}", strip_ansi(r));
            }
            let text: String = rows.iter().map(|r| strip_ansi(r) + "\n").collect();
            if w >= 40 {
                assert_eq!(text.matches("Explore code").count(), 1, "w={w}: {text}");
                assert_eq!(text.matches("calls").count(), 1, "w={w}: {text}");
            }
            assert!(text.contains("↳"), "w={w}: {text}");
        }
        let (rows, _) = ui.frame(120, 24);
        let text: String = rows.iter().map(|r| strip_ansi(r) + "\n").collect();
        assert!(text.contains("5/8 calls") && text.contains("1 failed"), "{text}");
        assert!(text.contains("file_2.rs)  error: no such file"), "the failure is explained: {text}");

        // The rest never run: the group settles with every call accounted for.
        ui.on_ev(Ev::Done);
        let (rows, _) = ui.frame(120, 24);
        let text: String = rows.iter().map(|r| strip_ansi(r) + "\n").collect();
        assert!(text.contains("✗ ⌕ Explore code  8 calls") && text.contains("1 failed · 3 not run"), "{text}");

        // Expanded, each call shows its own row with its state.
        ui.toggle_expand_tools();
        let (rows, _) = ui.frame(120, 40);
        let text: String = rows.iter().map(|r| strip_ansi(r) + "\n").collect();
        assert!(text.contains("file_7.rs)  skipped") && text.contains("Read(src"), "{text}");
        ui.toggle_expand_tools();

        // The tool view opens on the failure and shows its arguments and output.
        ui.command("tools");
        assert!(matches!(ui.panel, Some(Panel::Tools { selected: 2, detail: None })));
        ui.on_key(key(KeyCode::Enter, KeyModifiers::NONE));
        let (rows, _) = ui.frame(80, 30);
        let text: String = rows.iter().map(|r| strip_ansi(r) + "\n").collect();
        for want in ["call 3 of 8", "Arguments", "Output", "error: no such file"] {
            assert!(text.contains(want), "missing {want}: {text}");
        }
        ui.on_key(key(KeyCode::Esc, KeyModifiers::NONE));
        assert!(matches!(ui.panel, Some(Panel::Tools { detail: None, .. })));
        ui.on_key(key(KeyCode::Esc, KeyModifiers::NONE));
        assert!(ui.panel.is_none());
    }

    #[test]
    fn resumed_sessions_keep_tool_groups_readable() {
        let (mut ui, _rx) = test_ui();
        let call = |id: &str, path: &str, r: Option<(bool, &str)>| Past::Call {
            round: 40,
            id: id.into(),
            name: "read".into(),
            input: json!({ "path": path }),
            result: r.map(|(ok, o)| (ok, o.to_string())),
        };
        let history = vec![
            Past::Said("user", "look around".into()),
            call("a", "src/a.rs", Some((true, "fn a() {}"))),
            call("b", "src/b.rs", Some((false, "src/b.rs: No such file or directory"))),
            call("c", "src/c.rs", None),
            Past::Said("assistant", "b is missing".into()),
        ];
        ui.on_ev(Ev::Session { id: "s9".into(), history, forked: false });
        let kinds: Vec<&str> = ui
            .items
            .iter()
            .map(|i| match &i.kind {
                Kind::User(_) => "user",
                Kind::Group { .. } => "group",
                Kind::Tool { .. } => "tool",
                Kind::Text(_) => "text",
                _ => "other",
            })
            .collect();
        assert_eq!(kinds, ["user", "group", "tool", "tool", "tool", "text"]);
        let (rows, _) = ui.frame(100, 20);
        let text: String = rows.iter().map(|r| strip_ansi(r) + "\n").collect();
        assert!(text.contains("✗ ⌕ Explore code  3 calls · 1 failed · 1 not run"), "{text}");
        assert!(text.contains("✗ ↳ Read(src/b.rs)  src/b.rs: No such file"), "{text}");
        assert!(!text.contains("0ms"), "no made-up timing for resumed calls: {text}");
    }

    #[test]
    fn group_row_reports_how_much_the_calls_overlapped() {
        let now = Instant::now();
        let start = now.checked_sub(Duration::from_secs(1)).unwrap_or(now);
        let stats = GroupStats { calls: 4, done: 4, busy: Duration::from_secs(4), end: Some(now), kinds: "grep 4".into(), ..Default::default() };
        let row = strip_ansi(&group_line("Explore code", start, &stats, 120, false));
        assert!(row.starts_with("✓ ⌕ Explore code  4 calls · 1.0s · 4.0× parallel · grep 4"), "{row}");
    }

    #[test]
    fn tool_view_explains_calls_it_cannot_cancel() {
        let (mut ui, _rx) = test_ui();
        ui.on_ev(Ev::Tool { round: 1, id: "nope".into(), name: "bash".into(), input: json!({ "command": "make" }) });
        ui.command("tools");
        ui.on_key(key(KeyCode::Char('x'), KeyModifiers::NONE));
        assert!(ui.toast.as_ref().is_some_and(|t| t.0.contains("can't be cancelled on its own")));
        assert!(ui.stopping.is_empty());
        ui.on_ev(Ev::ToolOut { id: "nope".into(), ok: true, out: "ok".into() });
        ui.on_key(key(KeyCode::Char('x'), KeyModifiers::NONE));
        assert!(ui.toast.as_ref().is_some_and(|t| t.0.contains("only a running call")));
    }

    fn mouse(ui: &mut Ui, kind: MouseEventKind, column: usize, row: usize) {
        let m = crossterm::event::MouseEvent { kind, column: column as u16, row: row as u16, modifiers: KeyModifiers::NONE };
        ui.handle(Msg::Term(Event::Mouse(m)));
    }

    fn copied() -> String {
        COPIED.with(|c| c.borrow().clone())
    }

    #[test]
    fn dragging_over_the_transcript_selects_and_copies_it() {
        let (mut ui, _rx) = test_ui();
        ui.items.push(Item::new(Kind::User("hello world".into())));
        ui.items.push(Item::new(Kind::Text("first line\nsecond line".into())));
        ui.items.iter_mut().for_each(|it| it.born = None);
        let (rows, _) = ui.frame(60, 20);
        let plain: Vec<String> = rows.iter().map(|r| strip_ansi(r)).collect();
        let r1 = plain.iter().position(|r| r.contains("first line")).unwrap();
        let r2 = plain.iter().position(|r| r.contains("second line")).unwrap();
        // Mouse columns are display columns, not bytes (`●` is one column, three bytes).
        let c1 = vis(&plain[r1][..plain[r1].find("first").unwrap()]);
        let c2 = vis(&plain[r2][..plain[r2].find("second").unwrap()]) + "second".len() - 1;
        mouse(&mut ui, MouseEventKind::Down(MouseButton::Left), c1, r1);
        mouse(&mut ui, MouseEventKind::Drag(MouseButton::Left), c2, r2);
        mouse(&mut ui, MouseEventKind::Up(MouseButton::Left), c2, r2);
        assert_eq!(copied(), "first line\nsecond");
        assert!(ui.toast.as_ref().is_some_and(|t| t.0.contains("copied 17 chars (selection)")));
        // What was copied stays highlighted until the next key.
        let (rows, caret) = ui.frame(60, 20);
        let mut lit = rows.clone();
        ui.shine(&mut lit, caret);
        let styles = |row: &str| {
            let mut all = vec![];
            glow::restyle(row, |_, _, st| all.push(*st));
            all
        };
        let marked = |y: usize| -> Vec<usize> {
            let (a, b) = (styles(&rows[y]), styles(&lit[y]));
            (0..a.len()).filter(|&x| a[x] != b[x]).collect()
        };
        assert_eq!((marked(r1), marked(r2)), ((c1..c1 + 10).collect(), (c1..=c2).collect()));
        // Ctrl+C copies the selection instead of interrupting or quitting.
        COPIED.with(|c| c.borrow_mut().clear());
        ui.on_key(key(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert_eq!(copied(), "first line\nsecond");
        assert!(ui.select.is_none() && ui.ctrl_c_at.is_none() && !ui.quit);
        // A click without a drag selects nothing.
        mouse(&mut ui, MouseEventKind::Down(MouseButton::Left), c1, r1);
        mouse(&mut ui, MouseEventKind::Up(MouseButton::Left), c1, r1);
        assert!(ui.select.is_none());
    }

    #[test]
    fn copy_command_takes_a_reply_code_output_or_everything() {
        let (mut ui, _rx) = test_ui();
        ui.copy_last("output");
        assert!(ui.items.last().is_some_and(|i| matches!(&i.kind, Kind::Note(n) if n.contains("no tool output"))));
        ui.items.push(Item::new(Kind::User("run it\nplease".into())));
        ui.on_ev(Ev::Tool { round: 1, id: "b".into(), name: "bash".into(), input: json!({ "command": "make" }) });
        ui.on_ev(Ev::ToolOut { id: "b".into(), ok: true, out: "built 3 targets".into() });
        ui.items.push(Item::new(Kind::Text("Done:\n```sh\nmake install\n```".into())));
        for (arg, want) in [
            ("", "Done:\n```sh\nmake install\n```"),
            ("code", "make install"),
            ("output", "built 3 targets"),
            ("all", "> run it\n> please\n\nDone:\n```sh\nmake install\n```"),
        ] {
            ui.copy_last(arg);
            assert_eq!(copied(), want, "/copy {arg}");
        }
        ui.set_input("/copy o");
        assert_eq!(ui.menu().iter().map(|e| e.label.clone()).collect::<Vec<_>>(), ["/copy output"]);
        // The tool view copies the selected call's output.
        COPIED.with(|c| c.borrow_mut().clear());
        ui.set_input("");
        ui.command("tools");
        ui.on_key(key(KeyCode::Char('c'), KeyModifiers::NONE));
        assert_eq!(copied(), "built 3 targets");
    }
}
