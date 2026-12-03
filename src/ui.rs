//! Terminal presentation layer — the rich CLI UI.
//!
//! Design contract (see `docs/UI.md`):
//!
//! - **Plain when piped.** When a stream is not a TTY, callers use
//!   the legacy plain rendering and stdout stays byte-for-byte what
//!   it has always been — scripts and tests parse it. Every styled
//!   surface is gated on [`Ui::rich`].
//! - **Progress lives on stderr.** Spinners and the live step log
//!   write to stderr only, and only when stderr is a TTY.
//! - **Color is opt-out.** `NO_COLOR`, `OAH_NO_COLOR`,
//!   `TERM=dumb`, and the global `--no-color` flag all disable
//!   ANSI color. `OAH_ASCII=1` forces ASCII glyphs; a non-UTF-8
//!   locale does the same.
//! - **Zero dependencies.** ANSI styling, box drawing, width
//!   measurement, and terminal-size detection (a contained
//!   `ioctl(TIOCGWINSZ)`) are hand-rolled here.
//!
//! A [`Ui`] is a small `Copy` value describing one stream's
//! capabilities: whether rich rendering is allowed at all, whether
//! color is on, whether Unicode glyphs are safe, and the layout
//! width. Detection is pure given an [`EnvFlags`] snapshot, which
//! keeps the gating logic unit-testable.

use std::io::Write;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

// ---------------------------------------------------------------------------
// Roles, glyphs, theme
// ---------------------------------------------------------------------------

/// Semantic color roles. Surfaces ask for a role, never a raw
/// color, so the palette stays consistent (see docs/UI.md).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    /// Product accent: headers, prompts, the current phase.
    Accent,
    /// Success: passes, completed steps, SHIP.
    Success,
    /// Warnings: hygiene findings, budget stops, candidates.
    Warn,
    /// Danger: failures, errors, BLOCK, out-of-scope.
    Danger,
    /// Informational highlights.
    Info,
    /// Secondary text: metadata, hints.
    Dim,
    /// Barely-there text: paths, ids, timestamps.
    Faint,
    /// Emphasis without color.
    Bold,
}

impl Role {
    fn fg_code(&self) -> &'static str {
        match self {
            Role::Accent => "1;36",
            Role::Success => "32",
            Role::Warn => "33",
            Role::Danger => "31",
            Role::Info => "34",
            Role::Dim => "2",
            Role::Faint => "90",
            Role::Bold => "1",
        }
    }
    /// Background code for chips (paired with a contrasting fg in
    /// [`Ui::chip`]).
    fn bg_code(&self) -> &'static str {
        match self {
            Role::Success => "42",
            Role::Danger => "41",
            Role::Warn => "43",
            Role::Accent => "46",
            Role::Info => "44",
            _ => "100",
        }
    }
    fn chip_fg(&self) -> &'static str {
        match self {
            Role::Warn | Role::Accent => "30",
            _ => "97",
        }
    }
}

/// The glyph vocabulary. Every glyph has a Unicode form and an
/// ASCII fallback; [`Ui::glyph`] picks by capability.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Glyph {
    Check,
    Cross,
    Warn,
    Dot,
    HollowDot,
    Arrow,
    Diamond,
    Fog,
    Blocked,
    Info,
}

impl Glyph {
    fn unicode(&self) -> &'static str {
        match self {
            Glyph::Check => "✓",
            Glyph::Cross => "✗",
            Glyph::Warn => "⚠",
            Glyph::Dot => "●",
            Glyph::HollowDot => "○",
            Glyph::Arrow => "→",
            Glyph::Diamond => "◆",
            Glyph::Fog => "░",
            Glyph::Blocked => "⊘",
            Glyph::Info => "ℹ",
        }
    }
    fn ascii(&self) -> &'static str {
        match self {
            Glyph::Check => "+",
            Glyph::Cross => "x",
            Glyph::Warn => "!",
            Glyph::Dot => "*",
            Glyph::HollowDot => "o",
            Glyph::Arrow => "->",
            Glyph::Diamond => "#",
            Glyph::Fog => "~",
            Glyph::Blocked => "0",
            Glyph::Info => "i",
        }
    }
}

// ---------------------------------------------------------------------------
// Detection
// ---------------------------------------------------------------------------

/// A snapshot of the environment variables that gate styling.
/// Split from [`detect`] so the gating matrix is unit-testable.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EnvFlags {
    /// `NO_COLOR` present (any value).
    pub no_color: bool,
    /// `OAH_NO_COLOR` present (any value).
    pub oah_no_color: bool,
    /// `TERM` is `dumb` (or unset on a stream we cannot probe).
    pub term_dumb: bool,
    /// `OAH_ASCII` set to anything but `0`/empty.
    pub oah_ascii: bool,
    /// Locale (`LC_ALL`/`LANG`) is set and carries no UTF-8 marker.
    pub lang_non_utf8: bool,
}

impl EnvFlags {
    pub fn from_env() -> EnvFlags {
        let term = std::env::var("TERM").unwrap_or_default();
        let locale = std::env::var("LC_ALL")
            .ok()
            .filter(|s| !s.is_empty())
            .or_else(|| std::env::var("LANG").ok())
            .unwrap_or_default();
        let lang_non_utf8 = !locale.is_empty()
            && !locale.to_lowercase().contains("utf-8")
            && !locale.to_lowercase().contains("utf8");
        EnvFlags {
            no_color: std::env::var_os("NO_COLOR").is_some(),
            oah_no_color: std::env::var_os("OAH_NO_COLOR").is_some(),
            term_dumb: term == "dumb",
            oah_ascii: std::env::var("OAH_ASCII")
                .map(|v| !v.is_empty() && v != "0")
                .unwrap_or(false),
            lang_non_utf8,
        }
    }
}

/// One stream's presentation capabilities.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ui {
    /// The stream is a TTY: rich rendering (boxes, tables, trees)
    /// is allowed. When false, callers must use the legacy plain
    /// rendering — output stays byte-for-byte stable for pipes.
    pub rich: bool,
    /// ANSI color is allowed (already accounts for `rich`).
    pub color: bool,
    /// Unicode glyphs are safe on this terminal.
    pub unicode: bool,
    /// Layout width in columns.
    pub width: usize,
}

/// The pure gating decision: TTY-ness + the `--no-color` flag +
/// the environment snapshot + a width.
pub fn detect(tty: bool, flag_no_color: bool, env: &EnvFlags, width: usize) -> Ui {
    let color = tty
        && !flag_no_color
        && !env.no_color
        && !env.oah_no_color
        && !env.term_dumb;
    let unicode = !env.oah_ascii && !env.term_dumb && !env.lang_non_utf8;
    Ui {
        rich: tty,
        color,
        unicode,
        width: width.clamp(24, 400),
    }
}

impl Ui {
    /// A non-rich Ui (piped stream): everything degrades to plain.
    pub fn plain(width: usize) -> Ui {
        Ui {
            rich: false,
            color: false,
            unicode: true,
            width,
        }
    }

    /// A fully styled Ui (tests and `oah ui preview`).
    pub fn styled(width: usize) -> Ui {
        Ui {
            rich: true,
            color: true,
            unicode: true,
            width,
        }
    }

    /// A rich Ui with color but ASCII glyphs.
    pub fn styled_ascii(width: usize) -> Ui {
        Ui {
            rich: true,
            color: true,
            unicode: false,
            width,
        }
    }

    /// Wrap `s` in the role's color (no-op without color).
    pub fn paint(&self, role: Role, s: &str) -> String {
        if self.color {
            format!("\x1b[{}m{s}\x1b[0m", role.fg_code())
        } else {
            s.to_string()
        }
    }

    /// A status chip: `[ PASS ]` — filled with the role's
    /// background when color is on, bracketed plain text otherwise.
    pub fn chip(&self, label: &str, role: Role) -> String {
        if self.color {
            format!(
                "\x1b[1;{};{}m {label} \x1b[0m",
                role.chip_fg(),
                role.bg_code()
            )
        } else {
            format!("[{label}]")
        }
    }

    pub fn glyph(&self, g: Glyph) -> &'static str {
        if self.unicode {
            g.unicode()
        } else {
            g.ascii()
        }
    }

    /// A glyph wrapped in a role's color.
    pub fn mark(&self, g: Glyph, role: Role) -> String {
        self.paint(role, self.glyph(g))
    }

    // -- box parts ----------------------------------------------------------

    fn tl(&self) -> &'static str {
        if self.unicode { "╭" } else { "+" }
    }
    fn tr(&self) -> &'static str {
        if self.unicode { "╮" } else { "+" }
    }
    fn bl(&self) -> &'static str {
        if self.unicode { "╰" } else { "+" }
    }
    fn br(&self) -> &'static str {
        if self.unicode { "╯" } else { "+" }
    }
    fn hz(&self) -> &'static str {
        if self.unicode { "─" } else { "-" }
    }
    fn vt(&self) -> &'static str {
        if self.unicode { "│" } else { "|" }
    }
    pub fn tree_branch(&self) -> &'static str {
        if self.unicode { "├─" } else { "|-" }
    }
    pub fn tree_last(&self) -> &'static str {
        if self.unicode { "└─" } else { "`-" }
    }
    pub fn tree_vert(&self) -> &'static str {
        if self.unicode { "│" } else { "|" }
    }

    // -- layout builders ----------------------------------------------------

    /// A horizontal rule, optionally carrying a title:
    /// `── title ────────────` across the layout width.
    pub fn rule(&self, title: Option<&str>) -> String {
        let hz = self.hz();
        let line = match title {
            Some(t) => {
                let head = format!("{hz}{hz} {t} ");
                let used = visible_width(&head);
                if used >= self.width {
                    truncate(&head, self.width)
                } else {
                    format!("{head}{}", hz.repeat(self.width - used))
                }
            }
            None => hz.repeat(self.width),
        };
        self.paint(Role::Accent, &line)
    }

    /// A titled box around `body` lines. The box sizes to the
    /// widest line (title included), capped at the layout width;
    /// longer lines are truncated. The border takes `accent`'s
    /// color; the title is bold accent.
    pub fn panel(&self, title: &str, body: &[String], accent: Role) -> String {
        let inner_w = body
            .iter()
            .map(|l| visible_width(l))
            .chain(std::iter::once(visible_width(title) + 2))
            .max()
            .unwrap_or(0)
            .min(self.width.saturating_sub(4));
        let box_w = inner_w + 4; // border + space on each side
        let mut out = String::new();
        // Top border: ╭─ title ─────╮
        let title_part = format!("{} {} ", self.hz(), self.paint(Role::Bold, title));
        let title_w = visible_width(title) + 3;
        let fill = box_w.saturating_sub(2 + title_w);
        out.push_str(&self.paint(
            accent,
            &format!("{}{}", self.tl(), self.hz()),
        ));
        out.push_str(&title_part);
        out.push_str(&self.paint(accent, &format!("{}{}", self.hz().repeat(fill), self.tr())));
        // Body.
        for line in body {
            let line = truncate(line, inner_w);
            out.push('\n');
            out.push_str(&self.paint(accent, self.vt()));
            out.push_str(&format!(" {} ", line));
            let pad = inner_w - visible_width(&line);
            out.push_str(&" ".repeat(pad));
            out.push_str(&self.paint(accent, self.vt()));
        }
        // Bottom border.
        out.push('\n');
        out.push_str(&self.paint(
            accent,
            &format!(
                "{}{}{}",
                self.bl(),
                self.hz().repeat(box_w - 2),
                self.br()
            ),
        ));
        out
    }

    /// Key–value rows: keys dimmed and aligned, values as given.
    pub fn kv(&self, rows: &[(String, String)]) -> Vec<String> {
        let key_w = rows.iter().map(|(k, _)| visible_width(k)).max().unwrap_or(0);
        rows.iter()
            .map(|(k, v)| {
                format!("{}  {}", self.paint(Role::Dim, &pad_to(k, key_w)), v)
            })
            .collect()
    }

    /// A column-aligned table. Column widths come from the widest
    /// cell (ANSI-aware); when the table exceeds the layout width
    /// the widest columns shrink (never below 8) and cells
    /// truncate. The header is bold accent over a rule.
    pub fn table(&self, headers: &[&str], rows: &[Vec<String>]) -> String {
        let n = headers.len();
        if n == 0 {
            return String::new();
        }
        let mut widths: Vec<usize> = headers.iter().map(|h| visible_width(h)).collect();
        for row in rows {
            for (i, cell) in row.iter().enumerate().take(n) {
                widths[i] = widths[i].max(visible_width(cell));
            }
        }
        let sep_w = 3; // " │ " / " | "
        let total = |w: &[usize]| w.iter().sum::<usize>() + sep_w * (n - 1);
        while total(&widths) > self.width {
            // Shrink the widest shrinkable column.
            let widest = (0..n)
                .filter(|&i| widths[i] > 8)
                .max_by_key(|&i| widths[i]);
            match widest {
                Some(i) => widths[i] -= 1,
                None => break,
            }
        }
        let sep = format!(" {} ", self.vt());
        let mut out = String::new();
        let header_cells: Vec<String> = headers
            .iter()
            .enumerate()
            .map(|(i, h)| self.paint(Role::Bold, &pad_to(&truncate(h, widths[i]), widths[i])))
            .collect();
        out.push_str(&header_cells.join(&sep));
        out.push('\n');
        let rule: Vec<String> = widths.iter().map(|w| self.hz().repeat(*w)).collect();
        out.push_str(&self.paint(Role::Faint, &rule.join(&sep)));
        for row in rows {
            out.push('\n');
            let cells: Vec<String> = (0..n)
                .map(|i| {
                    let cell = row.get(i).map(|s| s.as_str()).unwrap_or("");
                    pad_to(&truncate(cell, widths[i]), widths[i])
                })
                .collect();
            out.push_str(&cells.join(&sep));
        }
        out
    }

    /// A progress bar for counted work: `██████░░░░ 3/10`.
    pub fn progress_bar(&self, done: usize, total: usize, bar_width: usize) -> String {
        let filled = if total == 0 {
            0
        } else {
            (done * bar_width) / total
        };
        let (full, empty) = if self.unicode {
            ("█", "░")
        } else {
            ("#", "-")
        };
        format!(
            "{}{} {done}/{total}",
            full.repeat(filled),
            empty.repeat(bar_width.saturating_sub(filled))
        )
    }
}

// ---------------------------------------------------------------------------
// Width measurement and text shaping (ANSI-aware)
// ---------------------------------------------------------------------------

/// Visible column width of a possibly-ANSI-styled string. CSI
/// sequences count zero; East-Asian wide ranges count two; every
/// other char counts one. (Combining marks count one — a known,
/// documented simplification.)
pub fn visible_width(s: &str) -> usize {
    let mut width = 0usize;
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            // CSI: ESC [ params... final byte in @..=~.
            match chars.next() {
                Some('[') => {
                    for c2 in chars.by_ref() {
                        if ('@'..='~').contains(&c2) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    // OSC: consume to BEL or ESC \.
                    let mut prev = '\0';
                    for c2 in chars.by_ref() {
                        if c2 == '\x07' || (prev == '\x1b' && c2 == '\\') {
                            break;
                        }
                        prev = c2;
                    }
                }
                _ => {}
            }
            continue;
        }
        width += if is_wide(c) { 2 } else { 1 };
    }
    width
}

fn is_wide(c: char) -> bool {
    let cp = c as u32;
    matches!(cp,
        0x1100..=0x115F | 0x2E80..=0xA4CF | 0xAC00..=0xD7A3
        | 0xF900..=0xFAFF | 0xFE30..=0xFE4F | 0xFF00..=0xFF60
        | 0xFFE0..=0xFFE6 | 0x1F300..=0x1F64F | 0x1F900..=0x1F9FF
        | 0x20000..=0x3FFFD)
}

/// Truncate to a visible width, ANSI-aware: escape sequences pass
/// through uncounted; when text is cut an ellipsis is appended
/// and any open styling is reset.
pub fn truncate(s: &str, max: usize) -> String {
    if visible_width(s) <= max {
        return s.to_string();
    }
    if max == 0 {
        return String::new();
    }
    let budget = max.saturating_sub(1); // room for the ellipsis
    let mut out = String::new();
    let mut width = 0usize;
    let mut styled = false;
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            // Copy the whole sequence through.
            out.push(c);
            styled = true;
            if let Some(&next) = chars.peek() {
                out.push(chars.next().unwrap());
                if next == '[' {
                    for c2 in chars.by_ref() {
                        out.push(c2);
                        if ('@'..='~').contains(&c2) {
                            break;
                        }
                    }
                }
            }
            continue;
        }
        let w = if is_wide(c) { 2 } else { 1 };
        if width + w > budget {
            break;
        }
        width += w;
        out.push(c);
    }
    out.push('…');
    if styled {
        out.push_str("\x1b[0m");
    }
    out
}

/// Middle-truncate (for paths): keep the head and the tail, join
/// with an ellipsis: `/home/u/…/sessions/s.jsonl`.
pub fn truncate_middle(s: &str, max: usize) -> String {
    let w = visible_width(s);
    if w <= max {
        return s.to_string();
    }
    if max < 4 {
        return truncate(s, max);
    }
    let keep = max - 1; // ellipsis
    let head = keep / 2 + keep % 2;
    let tail = keep / 2;
    let head_s: String = s.chars().take(head).collect();
    let tail_s: String = {
        let chars: Vec<char> = s.chars().collect();
        chars[chars.len().saturating_sub(tail)..].iter().collect()
    };
    format!("{head_s}…{tail_s}")
}

/// Pad with trailing spaces to a visible width.
pub fn pad_to(s: &str, width: usize) -> String {
    let w = visible_width(s);
    if w >= width {
        s.to_string()
    } else {
        format!("{s}{}", " ".repeat(width - w))
    }
}

/// Word-wrap plain text to `width` columns; long words are
/// hard-split. Returns at least one (possibly empty) line.
pub fn wrap(text: &str, width: usize) -> Vec<String> {
    let width = width.max(8);
    let mut lines: Vec<String> = Vec::new();
    for raw in text.lines() {
        if raw.trim().is_empty() {
            lines.push(String::new());
            continue;
        }
        let mut cur = String::new();
        for word in raw.split_whitespace() {
            if visible_width(word) > width {
                if !cur.is_empty() {
                    lines.push(std::mem::take(&mut cur));
                }
                // Hard-split the over-long word into width-sized
                // chunks (char-based; words here are plain text).
                let mut rest = word.to_string();
                while visible_width(&rest) > width {
                    let take: String = rest.chars().take(width).collect();
                    let n = take.chars().count();
                    lines.push(take);
                    rest = rest.chars().skip(n).collect();
                }
                cur = rest;
                continue;
            }
            let need = if cur.is_empty() {
                visible_width(word)
            } else {
                visible_width(&cur) + 1 + visible_width(word)
            };
            if need > width && !cur.is_empty() {
                lines.push(std::mem::take(&mut cur));
                cur = word.to_string();
            } else if cur.is_empty() {
                cur = word.to_string();
            } else {
                cur.push(' ');
                cur.push_str(word);
            }
        }
        lines.push(cur);
    }
    if lines.is_empty() {
        lines.push(String::new());
    }
    lines
}

// ---------------------------------------------------------------------------
// Humanizers
// ---------------------------------------------------------------------------

fn scaled(v: f64, suffix: &str) -> String {
    let s = format!("{v:.2}");
    let s = s.trim_end_matches('0').trim_end_matches('.');
    format!("{s}{suffix}")
}

/// `999` → "999", `1234` → "1.23k", `1234567` → "1.23M".
pub fn human_tokens(n: u64) -> String {
    if n < 1_000 {
        format!("{n}")
    } else if n < 1_000_000 {
        scaled(n as f64 / 1_000.0, "k")
    } else if n < 1_000_000_000 {
        scaled(n as f64 / 1_000_000.0, "M")
    } else {
        scaled(n as f64 / 1_000_000_000.0, "B")
    }
}

/// `340ms`, `1.2s`, `2m 05s`, `1h 03m`.
pub fn human_duration(d: Duration) -> String {
    let ms = d.as_millis();
    if ms < 1_000 {
        format!("{ms}ms")
    } else if ms < 60_000 {
        let s = ms as f64 / 1_000.0;
        if s < 10.0 {
            format!("{s:.1}s")
        } else {
            format!("{}s", ms / 1_000)
        }
    } else if ms < 3_600_000 {
        format!("{}m {:02}s", ms / 60_000, (ms % 60_000) / 1_000)
    } else {
        format!("{}h {:02}m", ms / 3_600_000, (ms % 3_600_000) / 60_000)
    }
}

/// `$0.0123` for a known cost; the honest "unknown" for `None`.
pub fn human_cost(cost: Option<f64>) -> String {
    match cost {
        None => "unknown".to_string(),
        Some(c) if c == 0.0 => "$0.00".to_string(),
        Some(c) if c < 1.0 => format!("${c:.4}"),
        Some(c) => format!("${c:.2}"),
    }
}

// ---------------------------------------------------------------------------
// Terminal size + process globals
// ---------------------------------------------------------------------------

/// Terminal width via `ioctl(TIOCGWINSZ)` — hand-rolled to keep
/// the dependency list at zero. Returns `None` off-Unix or when
/// the fd is not a terminal.
#[cfg(unix)]
fn ioctl_width(fd: i32) -> Option<usize> {
    #[repr(C)]
    struct Winsize {
        ws_row: u16,
        ws_col: u16,
        ws_xpixel: u16,
        ws_ypixel: u16,
    }
    extern "C" {
        fn ioctl(fd: i32, request: usize, ...) -> i32;
    }
    #[cfg(target_os = "macos")]
    const TIOCGWINSZ: usize = 0x4008_7468;
    #[cfg(not(target_os = "macos"))]
    const TIOCGWINSZ: usize = 0x5413;
    let mut ws = Winsize {
        ws_row: 0,
        ws_col: 0,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    let rc = unsafe { ioctl(fd, TIOCGWINSZ, &mut ws as *mut Winsize) };
    if rc == 0 && ws.ws_col > 0 {
        Some(ws.ws_col as usize)
    } else {
        None
    }
}

#[cfg(not(unix))]
fn ioctl_width(_fd: i32) -> Option<usize> {
    None
}

/// Layout width: `OAH_WIDTH` → `COLUMNS` → the terminal itself
/// (stdout, then stderr) → 80.
pub fn detect_width() -> usize {
    for var in ["OAH_WIDTH", "COLUMNS"] {
        if let Ok(v) = std::env::var(var) {
            if let Ok(n) = v.trim().parse::<usize>() {
                if n >= 20 {
                    return n.min(400);
                }
            }
        }
    }
    ioctl_width(1).or_else(|| ioctl_width(2)).unwrap_or(80)
}

static FLAG_NO_COLOR: AtomicBool = AtomicBool::new(false);
static OUT_UI: OnceLock<Ui> = OnceLock::new();
static ERR_UI: OnceLock<Ui> = OnceLock::new();

/// Record the global `--no-color` flag. Called once from `main`
/// before any rendering.
pub fn init(no_color: bool) {
    FLAG_NO_COLOR.store(no_color, Ordering::Relaxed);
}

fn flag_no_color() -> bool {
    FLAG_NO_COLOR.load(Ordering::Relaxed)
}

/// The stdout presentation capabilities.
pub fn out() -> Ui {
    use std::io::IsTerminal;
    *OUT_UI.get_or_init(|| {
        detect(
            std::io::stdout().is_terminal(),
            flag_no_color(),
            &EnvFlags::from_env(),
            detect_width(),
        )
    })
}

/// The stderr presentation capabilities (progress lives here).
pub fn err() -> Ui {
    use std::io::IsTerminal;
    *ERR_UI.get_or_init(|| {
        detect(
            std::io::stderr().is_terminal(),
            flag_no_color(),
            &EnvFlags::from_env(),
            detect_width(),
        )
    })
}

/// A forced-rich Ui for `oah ui preview`: rich rendering even
/// when piped (it is a preview, explicitly requested), with color
/// still honoring the opt-out env vars and `--no-color`.
pub fn preview() -> Ui {
    detect(true, flag_no_color(), &EnvFlags::from_env(), detect_width())
}

// ---------------------------------------------------------------------------
// Spinner (stderr, TTY only)
// ---------------------------------------------------------------------------

const SPINNER_UNICODE: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
const SPINNER_ASCII: [&str; 4] = ["|", "/", "-", "\\"];

/// An animated one-line progress indicator on stderr. The line is
/// owned by the spinner while it runs: other stderr output goes
/// through [`Spinner::clear_line`] + [`Spinner::redraw`] (see
/// [`StepLog::notice`]) so the two never garble each other.
pub struct Spinner {
    stop: Arc<AtomicBool>,
    frame: Arc<AtomicUsize>,
    text: Arc<Mutex<String>>,
    handle: Option<std::thread::JoinHandle<()>>,
    ui: Ui,
}

impl Spinner {
    /// Start spinning with `text`. `None` when the stream is not
    /// rich — no thread, no output.
    pub fn start(ui: Ui, text: String) -> Option<Spinner> {
        if !ui.rich {
            return None;
        }
        let stop = Arc::new(AtomicBool::new(false));
        let frame = Arc::new(AtomicUsize::new(0));
        let text = Arc::new(Mutex::new(text));
        let (s2, f2, t2) = (stop.clone(), frame.clone(), text.clone());
        let handle = std::thread::spawn(move || loop {
            if s2.load(Ordering::Relaxed) {
                break;
            }
            let i = f2.fetch_add(1, Ordering::Relaxed);
            let fr = if ui.unicode {
                SPINNER_UNICODE[i % SPINNER_UNICODE.len()]
            } else {
                SPINNER_ASCII[i % SPINNER_ASCII.len()]
            };
            let txt = t2.lock().map(|t| t.clone()).unwrap_or_default();
            eprint!("\r\x1b[K{} {}", ui.paint(Role::Accent, fr), txt);
            let _ = std::io::stderr().flush();
            for _ in 0..11 {
                if s2.load(Ordering::Relaxed) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            if s2.load(Ordering::Relaxed) {
                break;
            }
        });
        Some(Spinner {
            stop,
            frame,
            text,
            handle: Some(handle),
            ui,
        })
    }

    pub fn set_text(&self, text: String) {
        if let Ok(mut t) = self.text.lock() {
            *t = text;
        }
    }

    /// Erase the spinner line (before printing something else).
    pub fn clear_line(&self) {
        eprint!("\r\x1b[K");
        let _ = std::io::stderr().flush();
    }

    /// Repaint the spinner line (after printing something else).
    pub fn redraw(&self) {
        let i = self.frame.load(Ordering::Relaxed);
        let fr = if self.ui.unicode {
            SPINNER_UNICODE[i % SPINNER_UNICODE.len()]
        } else {
            SPINNER_ASCII[i % SPINNER_ASCII.len()]
        };
        let txt = self.text.lock().map(|t| t.clone()).unwrap_or_default();
        eprint!("\r\x1b[K{} {}", self.ui.paint(Role::Accent, fr), txt);
        let _ = std::io::stderr().flush();
    }

    /// Stop the animation and erase the line.
    pub fn finish(mut self) {
        self.shutdown();
    }

    fn shutdown(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
        self.clear_line();
    }
}

impl Drop for Spinner {
    fn drop(&mut self) {
        if self.handle.is_some() {
            self.shutdown();
        }
    }
}

// ---------------------------------------------------------------------------
// StepLog — the live step view (stderr)
// ---------------------------------------------------------------------------

struct OpenStep {
    name: String,
    summary: String,
    depth: usize,
    delegating: bool,
    start: Instant,
}

/// A live, tree-shaped log of in-flight steps (tool calls) on
/// stderr. While a step runs, the spinner line shows it; when it
/// finishes, a permanent line lands with its status glyph and
/// elapsed time. Delegating steps (subagent calls) indent
/// everything beneath them. Inert when the stream is not rich —
/// callers fall back to their legacy prints.
pub struct StepLog {
    ui: Ui,
    stack: Vec<OpenStep>,
    spinner: Option<Spinner>,
}

impl StepLog {
    pub fn new(ui: Ui) -> StepLog {
        StepLog {
            ui,
            stack: Vec::new(),
            spinner: None,
        }
    }

    fn indent(&self, depth: usize) -> String {
        let unit = if self.ui.unicode { "│ " } else { "| " };
        unit.repeat(depth)
    }

    /// Begin a step. `delegating` steps (e.g. the `task` tool)
    /// raise the indent depth of everything that follows until
    /// they end.
    pub fn begin(&mut self, name: &str, summary: &str, delegating: bool) {
        let depth = self.stack.iter().filter(|s| s.delegating).count();
        self.stack.push(OpenStep {
            name: name.to_string(),
            summary: summary.to_string(),
            depth,
            delegating,
            start: Instant::now(),
        });
        self.refresh_spinner();
    }

    /// Finish the most recent open step with this name, printing
    /// its permanent line (glyph, name, summary, elapsed).
    pub fn end(&mut self, name: &str, ok: bool) {
        let Some(pos) = self.stack.iter().rposition(|s| s.name == name) else {
            return;
        };
        let step = self.stack.remove(pos);
        if self.ui.rich {
            self.stop_spinner();
            let glyph = if ok {
                self.ui.mark(Glyph::Check, Role::Success)
            } else {
                self.ui.mark(Glyph::Cross, Role::Danger)
            };
            let elapsed = self.ui.paint(
                Role::Faint,
                &format!("· {}", human_duration(step.start.elapsed())),
            );
            eprintln!(
                "{}{} {} {} {}",
                self.indent(step.depth),
                glyph,
                self.ui.paint(Role::Bold, &step.name),
                step.summary,
                elapsed
            );
            self.refresh_spinner();
        }
    }

    /// Print a notice line without garbling the spinner.
    pub fn notice(&mut self, line: &str) {
        if self.ui.rich {
            if let Some(sp) = &self.spinner {
                sp.clear_line();
            }
            eprintln!("{line}");
            if let Some(sp) = &self.spinner {
                sp.redraw();
            }
        } else {
            eprintln!("{line}");
        }
    }

    fn refresh_spinner(&mut self) {
        if !self.ui.rich {
            return;
        }
        match self.stack.last() {
            Some(top) => {
                let text = format!(
                    "{}{} {}",
                    self.indent(top.depth),
                    self.ui.paint(Role::Bold, &top.name),
                    top.summary
                );
                match &self.spinner {
                    Some(sp) => sp.set_text(text),
                    None => self.spinner = Spinner::start(self.ui, text),
                }
            }
            None => self.stop_spinner(),
        }
    }

    fn stop_spinner(&mut self) {
        if let Some(sp) = self.spinner.take() {
            sp.finish();
        }
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn env(no_color: bool, oah_no_color: bool, term_dumb: bool, oah_ascii: bool) -> EnvFlags {
        EnvFlags {
            no_color,
            oah_no_color,
            term_dumb,
            oah_ascii,
            lang_non_utf8: false,
        }
    }

    #[test]
    fn detect_gates_color_on_tty_and_envs() {
        let clean = env(false, false, false, false);
        let ui = detect(true, false, &clean, 100);
        assert!(ui.rich && ui.color && ui.unicode);
        // Not a TTY: never rich, never color.
        let ui = detect(false, false, &clean, 100);
        assert!(!ui.rich && !ui.color);
        // Each opt-out kills color but keeps rich layout.
        for e in [
            env(true, false, false, false),
            env(false, true, false, false),
            env(false, false, true, false),
        ] {
            let ui = detect(true, false, &e, 100);
            assert!(ui.rich && !ui.color, "env {e:?}");
        }
        // The --no-color flag kills color too.
        assert!(!detect(true, true, &clean, 100).color);
        // TERM=dumb also kills unicode glyphs.
        assert!(!detect(true, false, &env(false, false, true, false), 100).unicode);
    }

    #[test]
    fn detect_ascii_fallbacks() {
        // OAH_ASCII forces ASCII glyphs but keeps color.
        let ui = detect(true, false, &env(false, false, false, true), 100);
        assert!(ui.color && !ui.unicode);
        assert_eq!(ui.glyph(Glyph::Check), "+");
        // Non-UTF-8 locale does the same.
        let mut e = env(false, false, false, false);
        e.lang_non_utf8 = true;
        assert!(!detect(true, false, &e, 100).unicode);
        // Unicode mode picks the real glyphs.
        let ui = Ui::styled(80);
        assert_eq!(ui.glyph(Glyph::Check), "✓");
        assert_eq!(ui.glyph(Glyph::Arrow), "→");
    }

    #[test]
    fn visible_width_ignores_ansi_and_counts_wide() {
        assert_eq!(visible_width("plain"), 5);
        assert_eq!(visible_width("\x1b[1;36mhello\x1b[0m"), 5);
        assert_eq!(visible_width("\x1b[42m PASS \x1b[0m"), 6);
        assert_eq!(visible_width("表表"), 4); // wide chars count 2
        assert_eq!(visible_width("a表b"), 4);
        assert_eq!(visible_width(""), 0);
    }

    #[test]
    fn truncate_is_ansi_aware() {
        let s = "\x1b[31mabcdefghij\x1b[0m";
        let t = truncate(s, 5);
        assert_eq!(visible_width(&t), 5);
        assert!(t.contains('…'));
        assert!(t.ends_with("\x1b[0m"), "open styling is reset: {t:?}");
        // Short strings pass through untouched.
        assert_eq!(truncate("abc", 10), "abc");
        assert_eq!(truncate("abcdefghij", 4), "abc…");
    }

    #[test]
    fn truncate_middle_keeps_head_and_tail() {
        let p = "/home/user/.local/share/oah/sessions/session-2026.jsonl";
        let t = truncate_middle(p, 24);
        assert!(visible_width(&t) <= 24);
        assert!(t.starts_with("/home"));
        assert!(t.ends_with(".jsonl"));
        assert!(t.contains('…'));
        assert_eq!(truncate_middle("short", 24), "short");
    }

    #[test]
    fn pad_to_uses_visible_width() {
        assert_eq!(pad_to("ab", 5), "ab   ");
        assert_eq!(pad_to("\x1b[32mab\x1b[0m", 5), "\x1b[32mab\x1b[0m   ");
        assert_eq!(pad_to("abcdef", 3), "abcdef");
    }

    #[test]
    fn humanizers() {
        assert_eq!(human_tokens(0), "0");
        assert_eq!(human_tokens(999), "999");
        assert_eq!(human_tokens(1_234), "1.23k");
        assert_eq!(human_tokens(12_300), "12.3k");
        assert_eq!(human_tokens(1_234_567), "1.23M");
        assert_eq!(human_duration(Duration::from_millis(340)), "340ms");
        assert_eq!(human_duration(Duration::from_millis(1_200)), "1.2s");
        assert_eq!(human_duration(Duration::from_secs(125)), "2m 05s");
        assert_eq!(human_duration(Duration::from_secs(3_900)), "1h 05m");
        assert_eq!(human_cost(None), "unknown");
        assert_eq!(human_cost(Some(0.0)), "$0.00");
        assert_eq!(human_cost(Some(0.0123)), "$0.0123");
        assert_eq!(human_cost(Some(12.5)), "$12.50");
    }

    #[test]
    fn chip_plain_vs_colored() {
        let plain = Ui::plain(80);
        assert_eq!(plain.chip("PASS", Role::Success), "[PASS]");
        assert!(!plain.chip("PASS", Role::Success).contains('\x1b'));
        let styled = Ui::styled(80);
        let chip = styled.chip("PASS", Role::Success);
        assert!(chip.contains('\x1b'));
        assert!(chip.contains("PASS"));
    }

    #[test]
    fn panel_unicode_and_ascii() {
        let ui = Ui::styled(60);
        let p = ui.panel("title", &["hello".to_string()], Role::Accent);
        assert!(p.contains('╭') && p.contains('╰') && p.contains("hello"));
        for line in p.lines() {
            assert!(visible_width(line) <= 60, "line too wide: {line}");
        }
        let ascii = Ui::styled_ascii(60);
        let p = ascii.panel("title", &["hello".to_string()], Role::Accent);
        assert!(p.contains('+') && p.contains('|'));
        assert!(!p.contains('╭'));
    }

    #[test]
    fn table_aligns_and_shrinks() {
        let ui = Ui::plain(40);
        let t = ui.table(
            &["name", "desc"],
            &[
                vec!["alpha".into(), "short".into()],
                vec!["beta".into(), "a much longer description here".into()],
            ],
        );
        let lines: Vec<&str> = t.lines().collect();
        assert_eq!(lines.len(), 4); // header, rule, 2 rows
        for line in &lines {
            assert!(visible_width(line) <= 40, "too wide: {line}");
        }
        // Columns align: the second column starts at the same
        // offset in both data rows.
        let off = |l: &str| l.find(|c| c == '|' || c == '│').unwrap();
        assert_eq!(off(lines[2]), off(lines[3]));
        // Styled mode colors the header but keeps the geometry.
        let styled = Ui::styled(40).table(&["a"], &[vec!["b".into()]]);
        assert!(styled.contains('\x1b'));
    }

    #[test]
    fn wrap_breaks_on_words() {
        let lines = wrap("the quick brown fox jumps", 10);
        assert!(lines.iter().all(|l| visible_width(l) <= 10));
        assert!(lines.len() >= 3);
        assert_eq!(wrap("", 10), vec!["".to_string()]);
    }

    #[test]
    fn progress_bar_counts() {
        let ui = Ui::styled(80);
        let bar = ui.progress_bar(3, 10, 10);
        assert!(bar.contains("3/10"));
        assert_eq!(bar.matches('█').count(), 3);
        let ascii = Ui::styled_ascii(80).progress_bar(1, 2, 4);
        assert!(ascii.contains("##--"));
    }

    #[test]
    fn step_log_inert_when_not_rich() {
        // A non-rich StepLog must produce no output and no panic;
        // callers use their legacy prints instead.
        let mut log = StepLog::new(Ui::plain(80));
        log.begin("bash", "ls", false);
        log.end("bash", true);
        log.end("never-began", false);
        // notice() degrades to a plain eprintln (what callers want
        // as their fallback); the begin/end lines above must not
        // have printed anything.
        log.notice("step-log notice fallback line");
    }
}
