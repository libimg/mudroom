//! Shared terminal styling, glyph fallback, RAII TTY spinner, `clap` theme,
//! and structured `--agent` output/error helpers for the `mud` CLI.
//!
//! Precedence (evaluated independently for `stdout` and `stderr`):
//! `--agent` / `MUDROOM_AGENT=1` > `--json` > `NO_COLOR` (non-empty) >
//! `FORCE_COLOR` / `CLICOLOR_FORCE` > `TERM=dumb` > `stream.is_terminal()`.
//!
//! All styling uses standard 16-color ANSI SGR attributes with no hardcoded
//! background colors so both light and dark terminals stay legible. Spinners
//! animate strictly on a real `stderr` TTY in [`OutputMode::Human`] (never on
//! pipes, `--json`, `--agent`, or when color is forced on a pipe) and erase
//! their line on finish, drop, or panic unwind.

use clap::builder::styling::{AnsiColor, Effects, Style, Styles};
use serde::Serialize;
use std::ffi::OsStr;
use std::fmt::Write as _;
use std::io::{self, IsTerminal, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// Schema identifier emitted by [`AgentError`] in [`OutputMode::Agent`].
pub(crate) const AGENT_ERROR_SCHEMA: &str = "mud.error@v1";
/// Environment variable enabling [`OutputMode::Agent`] (`1`, `true`, or `yes`).
pub(crate) const ENV_MUDROOM_AGENT: &str = "MUDROOM_AGENT";
/// Upper bound accepted when parsing `COLUMNS`.
pub(crate) const MAX_TERMINAL_COLUMNS: usize = 1000;
/// Fallback terminal width when `COLUMNS` is unset or invalid.
pub(crate) const DEFAULT_TERMINAL_COLUMNS: usize = 80;

const MIN_CARD_WIDTH: usize = 36;
const MAX_CARD_WIDTH: usize = 96;
const SPINNER_INTERVAL: Duration = Duration::from_millis(80);
const SPINNER_ELAPSED_AFTER: Duration = Duration::from_millis(200);
const ANSI_RESET: &str = "\x1b[0m";
const ANSI_CLEAR_LINE: &str = "\r\x1b[2K";

static AGENT_FLAG: AtomicBool = AtomicBool::new(false);
static JSON_FLAG: AtomicBool = AtomicBool::new(false);

/// Effective CLI presentation mode for a single output stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OutputMode {
    /// Interactive TTY (or forced color): ANSI colors, glyphs, and crisp cards.
    Human,
    /// Non-TTY pipe, `--json`, `NO_COLOR`, or `TERM=dumb`: ANSI-free, animation-free text.
    Plain,
    /// `--agent` or `MUDROOM_AGENT=1`: deterministic, ANSI-free, compact JSON and error envelopes.
    Agent,
}

/// Snapshot of environment and stream signals used to resolve [`OutputMode`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct ModeEnv<'a> {
    pub agent_flag: bool,
    pub mudroom_agent: Option<&'a str>,
    pub json_flag: bool,
    pub no_color: Option<&'a str>,
    pub force_color: Option<&'a str>,
    pub clicolor_force: Option<&'a str>,
    pub term: Option<&'a str>,
    pub is_tty: bool,
}

/// Crisp Unicode glyphs with ASCII fallback for non-UTF-8 locales and `TERM=dumb`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Glyphs {
    pub brand: &'static str,
    pub ok: &'static str,
    pub err: &'static str,
    pub warn: &'static str,
    pub step: &'static str,
    pub dot: &'static str,
    pub rule: &'static str,
    pub arrow: &'static str,
    pub tl: &'static str,
    pub tr: &'static str,
    pub bl: &'static str,
    pub br: &'static str,
    pub vert: &'static str,
    pub spinner: &'static [&'static str],
}

/// Unicode glyph set for UTF-8 terminals.
pub(crate) const UNICODE_GLYPHS: Glyphs = Glyphs {
    brand: "◆",
    ok: "✓",
    err: "✗",
    warn: "⚠",
    step: "▸",
    dot: "·",
    rule: "─",
    arrow: "→",
    tl: "╭",
    tr: "╮",
    bl: "╰",
    br: "╯",
    vert: "│",
    spinner: &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"],
};

/// Pure-ASCII glyph set for `LC_ALL=C`, `POSIX`, and `TERM=dumb`.
pub(crate) const ASCII_GLYPHS: Glyphs = Glyphs {
    brand: "*",
    ok: "+",
    err: "x",
    warn: "!",
    step: ">",
    dot: ".",
    rule: "-",
    arrow: "->",
    tl: "+",
    tr: "+",
    bl: "+",
    br: "+",
    vert: "|",
    spinner: &["-", "\\", "|", "/"],
};

/// Sets the process-wide `--agent` flag state.
pub(crate) fn set_agent_mode(enabled: bool) {
    AGENT_FLAG.store(enabled, Ordering::Relaxed);
}

/// Sets the process-wide `--json` flag state.
pub(crate) fn set_json_mode(enabled: bool) {
    JSON_FLAG.store(enabled, Ordering::Relaxed);
}

/// Scans an argv iterator (stopping at `--`) for `--agent` and `--json` and records them.
pub(crate) fn init_from_args<I, S>(args: I)
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let mut found_agent = false;
    let mut found_json = false;
    for arg in args.into_iter().skip(1) {
        let s = arg.as_ref();
        if s == OsStr::new("--") {
            break;
        }
        if s == OsStr::new("--agent") {
            found_agent = true;
        } else if s == OsStr::new("--json") {
            found_json = true;
        }
    }
    if found_agent {
        set_agent_mode(true);
    }
    if found_json {
        set_json_mode(true);
    }
}

/// Initializes process-wide `--agent` and `--json` flags from `std::env::args_os()`.
pub(crate) fn init_from_env_args() {
    init_from_args(std::env::args_os());
}

fn parse_truthy_env(raw: Option<&str>) -> bool {
    raw.is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
}

fn parse_force_color_env(raw: Option<&str>) -> bool {
    raw.is_some_and(|v| {
        let trimmed = v.trim();
        !trimmed.is_empty() && trimmed != "0" && !trimmed.eq_ignore_ascii_case("false")
    })
}

/// Returns `true` when `MUDROOM_AGENT` is set to `1`, `true`, or `yes`.
pub(crate) fn env_agent_enabled() -> bool {
    let raw = std::env::var(ENV_MUDROOM_AGENT).ok();
    parse_truthy_env(raw.as_deref())
}

/// Returns `true` when `--agent` was passed or `MUDROOM_AGENT` is enabled.
pub(crate) fn is_agent() -> bool {
    AGENT_FLAG.load(Ordering::Relaxed) || env_agent_enabled()
}

/// Returns `true` when `--json` was passed.
pub(crate) fn is_json() -> bool {
    JSON_FLAG.load(Ordering::Relaxed)
}

/// Returns `true` when `NO_COLOR` is set to a non-empty value.
pub(crate) fn env_no_color() -> bool {
    std::env::var_os("NO_COLOR").is_some_and(|v| !v.is_empty())
}

/// Returns `true` when `TERM` is `dumb` (case-insensitive).
pub(crate) fn is_dumb_term(term: Option<&str>) -> bool {
    term.is_some_and(|t| t.trim().eq_ignore_ascii_case("dumb"))
}

/// Returns `true` when the process `TERM` is `dumb`.
pub(crate) fn env_is_dumb_term() -> bool {
    let raw = std::env::var("TERM").ok();
    is_dumb_term(raw.as_deref())
}

/// Resolves [`OutputMode`] deterministically from [`ModeEnv`].
pub(crate) fn resolve_output_mode(env: ModeEnv<'_>) -> OutputMode {
    if env.agent_flag || parse_truthy_env(env.mudroom_agent) {
        return OutputMode::Agent;
    }
    if env.json_flag {
        return OutputMode::Plain;
    }
    if env.no_color.is_some_and(|v| !v.is_empty()) {
        return OutputMode::Plain;
    }
    if parse_force_color_env(env.force_color) || parse_force_color_env(env.clicolor_force) {
        return OutputMode::Human;
    }
    if is_dumb_term(env.term) || !env.is_tty {
        return OutputMode::Plain;
    }
    OutputMode::Human
}

fn detect_mode_for_tty(is_tty: bool) -> OutputMode {
    let mudroom_agent = std::env::var(ENV_MUDROOM_AGENT).ok();
    let no_color = env_no_color().then_some("1");
    let force_color = std::env::var("FORCE_COLOR").ok();
    let clicolor_force = std::env::var("CLICOLOR_FORCE").ok();
    let term = std::env::var("TERM").ok();
    resolve_output_mode(ModeEnv {
        agent_flag: AGENT_FLAG.load(Ordering::Relaxed),
        mudroom_agent: mudroom_agent.as_deref(),
        json_flag: JSON_FLAG.load(Ordering::Relaxed),
        no_color,
        force_color: force_color.as_deref(),
        clicolor_force: clicolor_force.as_deref(),
        term: term.as_deref(),
        is_tty,
    })
}

/// Detects UTF-8 support from `LC_ALL`, `LC_CTYPE`, and `LANG` (in POSIX precedence order).
/// Defaults to `true` when none of the three locale variables is set.
pub(crate) fn detect_utf8_locale(
    lc_all: Option<&str>,
    lc_ctype: Option<&str>,
    lang: Option<&str>,
) -> bool {
    let chosen = [lc_all, lc_ctype, lang]
        .into_iter()
        .flatten()
        .map(str::trim)
        .find(|s| !s.is_empty());
    match chosen {
        None => true,
        Some(val) => {
            let lc = val.to_ascii_lowercase();
            lc.contains("utf-8") || lc.contains("utf8")
        }
    }
}

/// Detects UTF-8 locale support from the current process environment.
pub(crate) fn env_is_utf8() -> bool {
    let lc_all = std::env::var("LC_ALL").ok();
    let lc_ctype = std::env::var("LC_CTYPE").ok();
    let lang = std::env::var("LANG").ok();
    detect_utf8_locale(lc_all.as_deref(), lc_ctype.as_deref(), lang.as_deref())
}

/// Parses a positive terminal column count clamped to `1..=MAX_TERMINAL_COLUMNS`.
pub(crate) fn parse_columns(raw: &str) -> Option<usize> {
    raw.trim()
        .parse::<usize>()
        .ok()
        .filter(|&c| (1..=MAX_TERMINAL_COLUMNS).contains(&c))
}

/// Returns the terminal column count from `COLUMNS`, defaulting to `80`.
pub(crate) fn terminal_columns() -> usize {
    std::env::var("COLUMNS")
        .ok()
        .and_then(|s| parse_columns(&s))
        .unwrap_or(DEFAULT_TERMINAL_COLUMNS)
}

/// Semantic terminal theme bound to a resolved [`OutputMode`], [`Glyphs`], and width.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Theme {
    pub mode: OutputMode,
    pub glyphs: &'static Glyphs,
    pub columns: usize,
    pub is_tty: bool,
}

impl Theme {
    /// Constructs a theme explicitly (useful for deterministic rendering and tests).
    pub(crate) const fn new(mode: OutputMode, unicode: bool, columns: usize, is_tty: bool) -> Self {
        Self {
            mode,
            glyphs: if unicode {
                &UNICODE_GLYPHS
            } else {
                &ASCII_GLYPHS
            },
            columns,
            is_tty,
        }
    }

    /// Resolves the theme for `stdout`.
    pub(crate) fn stdout() -> Self {
        Self::for_stream(io::stdout().is_terminal())
    }

    /// Resolves the theme for `stderr`.
    pub(crate) fn stderr() -> Self {
        Self::for_stream(io::stderr().is_terminal())
    }

    fn for_stream(is_tty: bool) -> Self {
        let mode = detect_mode_for_tty(is_tty);
        let unicode = env_is_utf8() && !env_is_dumb_term();
        Self::new(mode, unicode, terminal_columns(), is_tty)
    }

    /// Returns `true` when rich ANSI styling is active.
    pub(crate) const fn is_human(self) -> bool {
        matches!(self.mode, OutputMode::Human)
    }

    /// Returns the active glyph table.
    pub(crate) const fn glyphs(self) -> &'static Glyphs {
        self.glyphs
    }

    /// Returns the matching [`clap::ColorChoice`] for this stream.
    pub(crate) const fn color_choice(self) -> clap::ColorChoice {
        match self.mode {
            OutputMode::Human => clap::ColorChoice::Always,
            OutputMode::Plain | OutputMode::Agent => clap::ColorChoice::Never,
        }
    }

    fn paint(self, sgr: &str, text: &str) -> String {
        if self.is_human() && !text.is_empty() {
            format!("\x1b[{sgr}m{text}{ANSI_RESET}")
        } else {
            text.to_string()
        }
    }

    /// Primary accent (cyan): paths, URLs, key metrics, and labels of interest.
    pub(crate) fn accent(self, text: &str) -> String {
        self.paint("36", text)
    }

    /// Positive status (green): pass, ready, active, enabled, complete.
    pub(crate) fn ok(self, text: &str) -> String {
        self.paint("32", text)
    }

    /// Warning status (amber/yellow): warnings, dry-run, deferred, needs action.
    pub(crate) fn warn(self, text: &str) -> String {
        self.paint("33", text)
    }

    /// Error status (bold red): failures, blocked states, and causal arrows.
    pub(crate) fn err(self, text: &str) -> String {
        self.paint("1;31", text)
    }

    /// Subtle chrome (dim): borders, separators, field labels, and hashes.
    pub(crate) fn dim(self, text: &str) -> String {
        self.paint("2", text)
    }

    /// High-contrast emphasis (bold): titles and primary names.
    pub(crate) fn bold(self, text: &str) -> String {
        self.paint("1", text)
    }

    /// Inline command, flag, short code, or identifier (bold cyan).
    pub(crate) fn code(self, text: &str) -> String {
        self.paint("1;36", text)
    }

    /// Sub-tool or live step attribution (magenta).
    pub(crate) fn step(self, text: &str) -> String {
        self.paint("35", text)
    }

    /// Formats a section/banner header with the brand glyph in `Human` mode.
    pub(crate) fn header(self, title: &str, subtitle: Option<&str>) -> String {
        let g = self.glyphs;
        if self.is_human() {
            match subtitle {
                Some(sub) if !sub.is_empty() => format!(
                    "{} {} {} {}",
                    self.accent(g.brand),
                    self.bold(title),
                    self.dim(g.dot),
                    self.dim(sub)
                ),
                _ => format!("{} {}", self.accent(g.brand), self.bold(title)),
            }
        } else {
            match subtitle {
                Some(sub) if !sub.is_empty() => format!("{title} ({sub})"),
                _ => title.to_string(),
            }
        }
    }

    /// Formats a positive status line (`✓ msg` in `Human`, `msg` otherwise).
    pub(crate) fn ok_line(self, msg: &str) -> String {
        if self.is_human() {
            format!("{} {msg}", self.ok(self.glyphs.ok))
        } else {
            msg.to_string()
        }
    }

    /// Formats a warning line (`⚠ msg` in `Human`, `warning: msg` otherwise).
    pub(crate) fn warn_line(self, msg: &str) -> String {
        if self.is_human() {
            format!("{} {msg}", self.warn(self.glyphs.warn))
        } else {
            format!("warning: {msg}")
        }
    }

    /// Formats a dim follow-up hint line (`▸ msg` in `Human`, `hint: msg` otherwise).
    pub(crate) fn hint_line(self, msg: &str) -> String {
        if self.is_human() {
            format!("{} {}", self.step(self.glyphs.step), self.dim(msg))
        } else {
            format!("hint: {msg}")
        }
    }

    /// Renders a width-bounded rounded-border summary card (`╭─ ◆ title ─╮`).
    pub(crate) fn card(self, title: &str, badge: Option<&str>, rows: &[(&str, String)]) -> String {
        let g = self.glyphs;
        let max_outer = self.columns.clamp(16, MAX_CARD_WIDTH);
        let min_outer = MIN_CARD_WIDTH.min(max_outer);

        let title_plain_len = visible_width(title);
        let badge_plain_len = badge.map_or(0, |b| visible_width(b) + 1);
        let header_chrome = 8;
        let title_max = max_outer.saturating_sub(header_chrome);
        let (title_shown, badge_shown) = if title_plain_len + badge_plain_len <= title_max {
            (title.to_string(), badge.map(str::to_string))
        } else {
            (truncate_visible(title, title_max), None)
        };
        let header_inner_len = visible_width(&title_shown)
            + badge_shown.as_deref().map_or(0, |b| visible_width(b) + 1);

        let key_w = rows
            .iter()
            .map(|(k, _)| visible_width(k))
            .max()
            .unwrap_or(0)
            .min(max_outer.saturating_sub(10));
        let max_row_inner = max_outer.saturating_sub(4);
        let val_max = if key_w == 0 {
            max_row_inner
        } else {
            max_row_inner.saturating_sub(key_w + 2)
        };

        let prepared: Vec<(String, String, usize)> = rows
            .iter()
            .map(|(k, v)| {
                let k_fit = truncate_visible(k, key_w);
                let v_fit = truncate_visible(v, val_max);
                let row_len = if key_w == 0 {
                    visible_width(&v_fit)
                } else {
                    key_w + 2 + visible_width(&v_fit)
                };
                (k_fit, v_fit, row_len)
            })
            .collect();

        let needed_outer = header_inner_len
            .saturating_add(header_chrome)
            .max(
                prepared
                    .iter()
                    .map(|(_, _, w)| w + 4)
                    .max()
                    .unwrap_or(min_outer),
            )
            .clamp(min_outer, max_outer);

        let top_dashes = needed_outer.saturating_sub(header_inner_len + 7);
        let mut out = String::new();
        let top_left = format!("{}{} ", g.tl, g.rule);
        let top_brand = g.brand;
        let top_badge = match &badge_shown {
            Some(b) => format!(" {}", self.ok(b)),
            None => String::new(),
        };
        let top_right = format!(" {}{}", g.rule.repeat(top_dashes), g.tr);
        let _ = writeln!(
            out,
            "{}{} {}{top_badge}{}",
            self.dim(&top_left),
            self.accent(top_brand),
            self.bold(&title_shown),
            self.dim(&top_right)
        );

        let inner_w = needed_outer.saturating_sub(4);
        for (k_fit, v_fit, row_len) in &prepared {
            let pad = " ".repeat(inner_w.saturating_sub(*row_len));
            if key_w == 0 {
                let _ = writeln!(
                    out,
                    "{} {v_fit}{pad} {}",
                    self.dim(g.vert),
                    self.dim(g.vert)
                );
            } else {
                let k_pad = " ".repeat(key_w.saturating_sub(visible_width(k_fit)));
                let _ = writeln!(
                    out,
                    "{} {}{k_pad}  {v_fit}{pad} {}",
                    self.dim(g.vert),
                    self.dim(k_fit),
                    self.dim(g.vert)
                );
            }
        }

        let bot = format!(
            "{}{}{}",
            g.bl,
            g.rule.repeat(needed_outer.saturating_sub(2)),
            g.br
        );
        let _ = write!(out, "{}", self.dim(&bot));
        out
    }

    /// Formats an error according to `self.mode` (`Agent` emits compact JSON;
    /// `Human` emits `✗ error: ...` with optional hint; `Plain` emits `error: ...`).
    pub(crate) fn format_error(self, err: &AgentError, raw: &str) -> String {
        match self.mode {
            OutputMode::Agent => err.to_json_compact(),
            OutputMode::Human => {
                let g = self.glyphs;
                let clean = strip_ansi(raw).replace('\r', "");
                let mut lines = clean.lines();
                let first = lines.next().unwrap_or("command failed").trim();
                let mut out = format!("{} {} {first}", self.err(g.err), self.err("error:"));
                for rest in lines {
                    let trimmed = rest.trim();
                    if !trimmed.is_empty() {
                        let _ = write!(out, "\n  {}", self.dim(trimmed));
                    }
                }
                if let Some(ref hint) = err.hint {
                    let _ = write!(out, "\n{}", self.hint_line(hint));
                }
                out
            }
            OutputMode::Plain => format!("error: {}", strip_ansi(raw).trim()),
        }
    }
}

/// Returns `clap::builder::Styles` matching our 16-color terminal theme.
pub(crate) fn clap_styles() -> Styles {
    Styles::styled()
        .header(
            Style::new()
                .fg_color(Some(AnsiColor::Cyan.into()))
                .effects(Effects::BOLD),
        )
        .usage(
            Style::new()
                .fg_color(Some(AnsiColor::Cyan.into()))
                .effects(Effects::BOLD),
        )
        .literal(
            Style::new()
                .fg_color(Some(AnsiColor::Cyan.into()))
                .effects(Effects::BOLD),
        )
        .placeholder(Style::new().fg_color(Some(AnsiColor::Yellow.into())))
        .valid(
            Style::new()
                .fg_color(Some(AnsiColor::Green.into()))
                .effects(Effects::BOLD),
        )
        .invalid(
            Style::new()
                .fg_color(Some(AnsiColor::Yellow.into()))
                .effects(Effects::BOLD),
        )
        .error(
            Style::new()
                .fg_color(Some(AnsiColor::Red.into()))
                .effects(Effects::BOLD),
        )
}

/// Prints a JSON value to `stdout`: compact single-line in [`OutputMode::Agent`],
/// pretty-printed otherwise (preserving `--json` behavior).
pub(crate) fn print_json<T: Serialize>(value: &T) -> Result<(), String> {
    let rendered = format_json(value)?;
    println!("{rendered}");
    Ok(())
}

/// Serializes a JSON value: compact in [`OutputMode::Agent`], pretty otherwise.
pub(crate) fn format_json<T: Serialize>(value: &T) -> Result<String, String> {
    if is_agent() {
        serde_json::to_string(value).map_err(|e| e.to_string())
    } else {
        serde_json::to_string_pretty(value).map_err(|e| e.to_string())
    }
}

/// Returns the first 12 characters of a digest for compact `Human` display.
pub(crate) fn short_sha(sha: &str) -> &str {
    match sha.char_indices().nth(12) {
        Some((idx, _)) => &sha[..idx],
        None => sha,
    }
}

/// Formats a short elapsed duration (e.g. `42ms`, `1.3s`).
pub(crate) fn format_duration(d: Duration) -> String {
    let ms = d.as_millis();
    if ms < 1000 {
        format!("{ms}ms")
    } else {
        format!("{:.1}s", d.as_secs_f64())
    }
}

fn csi_end(bytes: &[u8], start: usize) -> Option<usize> {
    if bytes.get(start) != Some(&0x1b) || bytes.get(start + 1) != Some(&b'[') {
        return None;
    }
    let mut i = start + 2;
    while i < bytes.len() && (0x20..=0x3f).contains(&bytes[i]) {
        i += 1;
    }
    if i < bytes.len() && (0x40..=0x7e).contains(&bytes[i]) {
        Some(i + 1)
    } else {
        None
    }
}

/// Strips ANSI CSI escape sequences (`\x1b[...<final>`) from `input`.
pub(crate) fn strip_ansi(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if let Some(end) = csi_end(bytes, i) {
            i = end;
            continue;
        }
        let ch = input[i..].chars().next().unwrap_or('\0');
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Counts visible Unicode scalar values after ignoring ANSI CSI escape sequences.
pub(crate) fn visible_width(input: &str) -> usize {
    let bytes = input.as_bytes();
    let mut i = 0;
    let mut count = 0;
    while i < bytes.len() {
        if let Some(end) = csi_end(bytes, i) {
            i = end;
            continue;
        }
        let ch = input[i..].chars().next().unwrap_or('\0');
        count += 1;
        i += ch.len_utf8();
    }
    count
}

/// Truncates `input` (preserving ANSI CSI sequences and closing with a reset if
/// truncated) so its [`visible_width`] is at most `max_chars`.
pub(crate) fn truncate_visible(input: &str, max_chars: usize) -> String {
    if visible_width(input) <= max_chars {
        return input.to_string();
    }
    if max_chars == 0 {
        return String::new();
    }
    let ellipsis = if max_chars >= 4 { "..." } else { "" };
    let keep = max_chars.saturating_sub(ellipsis.len());
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0;
    let mut seen = 0;
    let mut saw_ansi = false;
    while i < bytes.len() && seen < keep {
        if let Some(end) = csi_end(bytes, i) {
            out.push_str(&input[i..end]);
            i = end;
            saw_ansi = true;
            continue;
        }
        let ch = input[i..].chars().next().unwrap_or('\0');
        out.push(ch);
        i += ch.len_utf8();
        seen += 1;
    }
    out.push_str(ellipsis);
    if saw_ansi {
        out.push_str(ANSI_RESET);
    }
    out
}

/// Machine-readable, ANSI-free error envelope emitted on `stderr` in [`OutputMode::Agent`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct AgentError {
    pub ok: bool,
    pub schema: &'static str,
    pub code: String,
    pub category: &'static str,
    pub message: String,
    pub exit_code: u8,
    pub retryable: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
}

fn is_error_code_token(tok: &str) -> bool {
    tok.len() >= 3
        && tok.starts_with("E_")
        && tok
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
}

fn extract_leading_code(msg: &str) -> Option<(&str, &str)> {
    let trimmed = msg.trim_start();
    if let Some(rest) = trimmed.strip_prefix('[')
        && let Some((code, after)) = rest.split_once(']')
        && is_error_code_token(code)
    {
        return Some((code, after.trim_start_matches([':', ' '])));
    }
    if let Some((code, after)) = trimmed.split_once(':')
        && is_error_code_token(code)
    {
        return Some((code, after.trim_start()));
    }
    None
}

fn classify_error(
    explicit_code: Option<&str>,
    msg: &str,
) -> (String, &'static str, bool, Option<&'static str>) {
    if let Some(code) = explicit_code {
        return (
            code.to_string(),
            "runtime",
            false,
            Some("Run `mud <command> --help` or `mud doctor` for diagnostics."),
        );
    }

    let lc = msg.to_ascii_lowercase();
    if lc.contains("sha-256 mismatch")
        || lc.contains("sha256 mismatch")
        || lc.contains("checksum mismatch")
    {
        (
            "E_CHECKSUM_MISMATCH".into(),
            "integrity",
            false,
            Some("Verify the release artifact and checksum, or retry `mud upgrade`."),
        )
    } else if lc.contains("doctor checks failed") || lc.contains("misconfigured") {
        (
            "E_DOCTOR".into(),
            "health",
            false,
            Some("Inspect provider env vars and endpoint URIs via `mud doctor --json`."),
        )
    } else if lc.contains("mutually exclusive")
        || lc.contains("cannot be combined")
        || lc.contains("refusing")
        || lc.starts_with("invalid ")
    {
        (
            "INVALID_INPUT".into(),
            "input",
            false,
            Some("Run `mud --help` or `mud <command> --help` for valid flags and inputs."),
        )
    } else if lc.contains("timed out") || lc.contains("timeout") {
        (
            "TIMEOUT".into(),
            "timeout",
            true,
            Some("Retry the command or increase the timeout."),
        )
    } else if lc.contains("does not exist")
        || lc.contains("no such file")
        || lc.contains("not found")
        || lc.contains("returned http 404")
    {
        (
            "NOT_FOUND".into(),
            "io",
            false,
            Some("Verify the path, config, version, or URI exists."),
        )
    } else {
        (
            "E_COMMAND_FAILED".into(),
            "runtime",
            false,
            Some("Run `mud <command> --help` for usage or `mud doctor` to check health."),
        )
    }
}

fn extract_usage_command(usage: &str) -> Option<String> {
    let tokens: Vec<&str> = usage
        .split_whitespace()
        .take_while(|tok| !tok.starts_with('[') && !tok.starts_with('<') && !tok.starts_with('-'))
        .collect();
    if tokens.is_empty() {
        None
    } else {
        Some(tokens.join(" "))
    }
}

impl AgentError {
    /// Builds a structured [`AgentError`] from a raw CLI error string and exit code.
    pub(crate) fn from_message(raw: &str, exit_code: u8) -> Self {
        let clean = strip_ansi(raw).replace('\r', "");
        let (explicit, body) = match extract_leading_code(&clean) {
            Some((code, rest)) if !rest.is_empty() => (Some(code), rest),
            Some((code, _)) => (Some(code), clean.trim()),
            None => (None, clean.trim()),
        };
        let (code, category, retryable, hint) = classify_error(explicit, body);
        Self {
            ok: false,
            schema: AGENT_ERROR_SCHEMA,
            code,
            category,
            message: body.to_string(),
            exit_code: exit_code.max(1),
            retryable,
            hint: hint.map(str::to_string),
        }
    }

    /// Builds a structured [`AgentError`] from a non-help/non-version [`clap::Error`].
    pub(crate) fn from_clap(err: &clap::Error) -> Self {
        let plain = strip_ansi(&err.render().to_string()).replace('\r', "");
        let exit_code = u8::try_from(err.exit_code().clamp(1, 255)).unwrap_or(2);
        let usage_line = plain
            .lines()
            .find_map(|l| l.trim().strip_prefix("Usage:").map(str::trim));
        let usage_cmd = usage_line.and_then(extract_usage_command);

        if err.kind() == clap::error::ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand {
            let cmd = usage_cmd.unwrap_or_else(|| "mud".into());
            let wants_subcmd = usage_line.is_some_and(|u| u.contains("<COMMAND>"));
            let message = if wants_subcmd {
                format!("missing required subcommand for `{cmd}`")
            } else {
                format!("missing required argument or subcommand for `{cmd}`")
            };
            let hint = if wants_subcmd && cmd != "mud" {
                format!("Run `{cmd} --help` for available subcommands and options.")
            } else {
                format!("Run `{cmd} --help` for available commands and options.")
            };
            return Self {
                ok: false,
                schema: AGENT_ERROR_SCHEMA,
                code: "INVALID_INPUT".into(),
                category: "input",
                message,
                exit_code,
                retryable: false,
                hint: Some(hint),
            };
        }

        let mut message: Option<String> = None;
        let mut in_message = false;
        let mut tip = None;
        for line in plain.lines() {
            let trimmed = line.trim();
            if message.is_none() {
                if let Some(rest) = trimmed.strip_prefix("error:") {
                    message = Some(rest.trim().to_string());
                    in_message = true;
                } else if !trimmed.is_empty() {
                    message = Some(trimmed.to_string());
                    in_message = true;
                }
                continue;
            }
            if in_message {
                let indented = line.starts_with(' ') || line.starts_with('\t');
                if indented && !trimmed.is_empty() && !trimmed.starts_with("tip:") {
                    if let Some(ref mut msg) = message {
                        if !msg.is_empty() {
                            msg.push(' ');
                        }
                        msg.push_str(trimmed);
                    }
                    continue;
                }
                in_message = false;
            }
            if tip.is_none()
                && let Some(rest) = trimmed.strip_prefix("tip:")
            {
                tip = Some(rest.trim().to_string());
            }
        }
        let default_hint = || {
            let cmd = usage_cmd.as_deref().unwrap_or("mud");
            format!("Run `{cmd} --help` for available commands and options.")
        };
        Self {
            ok: false,
            schema: AGENT_ERROR_SCHEMA,
            code: "INVALID_INPUT".into(),
            category: "input",
            message: message.unwrap_or_else(|| "invalid CLI arguments".into()),
            exit_code,
            retryable: false,
            hint: Some(tip.unwrap_or_else(default_hint)),
        }
    }

    /// Serializes this error as compact single-line JSON without panicking.
    pub(crate) fn to_json_compact(&self) -> String {
        serde_json::to_string(self).unwrap_or_else(|_| {
            format!(
                "{{\"ok\":false,\"schema\":\"{AGENT_ERROR_SCHEMA}\",\"code\":\"E_COMMAND_FAILED\",\"category\":\"runtime\",\"message\":\"error serialization failed\",\"exit_code\":{},\"retryable\":false}}",
                self.exit_code
            )
        })
    }
}

/// Emits a formatted error to `stderr` according to `Theme::stderr()`.
pub(crate) fn emit_error(raw: &str, exit_code: u8) {
    let theme = Theme::stderr();
    let err = AgentError::from_message(raw, exit_code);
    eprintln!("{}", theme.format_error(&err, raw));
}

/// Emits a formatted [`clap::Error`] (for invalid arguments) to `stderr`.
pub(crate) fn emit_clap_error(err: &clap::Error) {
    let theme = Theme::stderr();
    match theme.mode {
        OutputMode::Agent => {
            eprintln!("{}", AgentError::from_clap(err).to_json_compact());
        }
        OutputMode::Human => {
            let rendered = err.render().ansi().to_string();
            if err.kind() == clap::error::ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand {
                let plain = strip_ansi(&rendered);
                let is_root = plain.lines().any(|l| l.starts_with("Usage: mud ["));
                eprint!("{}", decorate_help(&rendered, theme, is_root));
            } else {
                eprint!("{rendered}");
            }
        }
        OutputMode::Plain => {
            let rendered = err.render().to_string();
            if err.kind() == clap::error::ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand {
                let is_root = rendered.lines().any(|l| l.starts_with("Usage: mud ["));
                eprint!("{}", decorate_help(&rendered, theme, is_root));
            } else {
                eprint!("{rendered}");
            }
        }
    }
}

const ROOT_HELP_GROUPS: &[(&str, &str)] =
    &[("io", "Workflow"), ("doctor", "Maintenance & Diagnostics")];

/// Decorates rendered `clap` help text with the brand glyph on the header line,
/// grouped section headings on root `mud --help`, and styled `Examples:` hints.
///
/// Emits zero ANSI escape sequences in `Plain` and `Agent` modes, and keeps
/// every subcommand line starting with `"  <name>"`.
pub(crate) fn decorate_help(rendered: &str, theme: Theme, is_root: bool) -> String {
    let g = theme.glyphs;
    let mut out = String::with_capacity(rendered.len() + 128);
    let mut in_commands = false;
    let mut emitted_command_heading = false;
    let mut heading_wrap: (String, String) = (String::new(), String::new());
    let mut first_non_empty = true;

    for line in rendered.lines() {
        let plain = strip_ansi(line);
        if first_non_empty && !plain.trim().is_empty() {
            first_non_empty = false;
            if is_root {
                let (head, about) = plain
                    .split_once(" - ")
                    .map(|(h, a)| (h.trim(), Some(a.trim().trim_end_matches('.'))))
                    .unwrap_or((plain.trim(), None));
                let (name, ver) = head.split_once(' ').unwrap_or((head, ""));
                if name == "mud" {
                    let sep = if g.dot == "." { "-" } else { g.dot };
                    if theme.is_human() {
                        let ver_part = if ver.is_empty() {
                            String::new()
                        } else {
                            format!(" {}", theme.dim(ver))
                        };
                        match about {
                            Some(a) if !a.is_empty() => {
                                let _ = writeln!(
                                    out,
                                    "{} {}{ver_part} {} {}",
                                    theme.accent(g.brand),
                                    theme.bold(name),
                                    theme.dim(sep),
                                    theme.dim(a)
                                );
                            }
                            _ => {
                                let _ = writeln!(
                                    out,
                                    "{} {}{ver_part}",
                                    theme.accent(g.brand),
                                    theme.bold(name)
                                );
                            }
                        }
                    } else {
                        match about {
                            Some(a) if !a.is_empty() => {
                                let _ = writeln!(out, "{} {head} {sep} {a}", g.brand);
                            }
                            _ => {
                                let _ = writeln!(out, "{} {head}", g.brand);
                            }
                        }
                    }
                    continue;
                }
            }
        }

        let emitted = if theme.is_human() {
            line
        } else {
            plain.as_str()
        };
        if is_root {
            if plain == "Commands:" {
                in_commands = true;
                emitted_command_heading = false;
                heading_wrap = if theme.is_human() {
                    line.split_once("Commands:")
                        .map(|(pre, post)| (pre.to_string(), post.to_string()))
                        .unwrap_or_default()
                } else {
                    (String::new(), String::new())
                };
                continue;
            }
            if in_commands {
                if plain.is_empty() || (!plain.starts_with(' ') && plain.ends_with(':')) {
                    in_commands = false;
                } else if let Some(cmd_name) = plain
                    .strip_prefix("  ")
                    .filter(|s| !s.starts_with(' '))
                    .and_then(|s| s.split_whitespace().next())
                {
                    if let Some((_, label)) = ROOT_HELP_GROUPS
                        .iter()
                        .find(|(anchor, _)| *anchor == cmd_name)
                    {
                        if emitted_command_heading {
                            let _ = writeln!(out);
                        }
                        let _ = writeln!(out, "{}{label}:{}", heading_wrap.0, heading_wrap.1);
                        emitted_command_heading = true;
                    } else if !emitted_command_heading {
                        let _ = writeln!(out, "{}Commands:{}", heading_wrap.0, heading_wrap.1);
                        emitted_command_heading = true;
                    }
                }
            }
        }

        if plain == "Examples:" && theme.is_human() {
            let _ = writeln!(out, "{}", theme.code("Examples:"));
            continue;
        }
        if plain.starts_with("  mud ") && theme.is_human() {
            let _ = writeln!(out, "  {} {}", theme.step(g.step), theme.dim(&plain[2..]));
            continue;
        }

        let _ = writeln!(out, "{emitted}");
    }
    out
}

struct SpinnerState {
    message: String,
    stopped: bool,
}

struct SpinnerInner {
    state: Arc<(Mutex<SpinnerState>, Condvar)>,
    writer: Arc<Mutex<Box<dyn Write + Send>>>,
    handle: Option<JoinHandle<()>>,
    started: Instant,
}

/// Animated, TTY-only RAII progress spinner writing strictly to `stderr`.
///
/// In [`OutputMode::Plain`], [`OutputMode::Agent`], `TERM=dumb`, `--json`,
/// `--agent`, or whenever `stderr` is not a real TTY, `Spinner` is a silent
/// no-op (zero threads, zero bytes, zero `\r`, zero `\x1b[`). Dropping an active
/// `Spinner` immediately stops its thread and erases the current line (`\r\x1b[2K`).
pub(crate) struct Spinner {
    inner: Option<SpinnerInner>,
}

fn lock_unpoisoned<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn write_spinner_frame(
    writer: &Mutex<Box<dyn Write + Send>>,
    theme: Theme,
    frame: &str,
    message: &str,
    elapsed: Duration,
) {
    let suffix = if elapsed >= SPINNER_ELAPSED_AFTER {
        format!(" {}", format_duration(elapsed))
    } else {
        String::new()
    };
    let max_msg = theme.columns.saturating_sub(3 + suffix.len()).max(8);
    let clean_msg = message.lines().next().unwrap_or("");
    let fitted = truncate_visible(clean_msg, max_msg);
    let mut w = lock_unpoisoned(writer);
    let _ = write!(
        w,
        "{ANSI_CLEAR_LINE}{} {fitted}{}",
        theme.accent(frame),
        theme.dim(&suffix)
    );
    let _ = w.flush();
}

impl Spinner {
    /// Starts an animated spinner on `stderr` if `stderr` is an interactive
    /// `Human` TTY; otherwise returns a silent no-op spinner.
    pub(crate) fn start(message: impl Into<String>) -> Self {
        let theme = Theme::stderr();
        if !theme.is_human() || !theme.is_tty || env_is_dumb_term() || is_json() || is_agent() {
            return Self { inner: None };
        }
        Self::spawn_with_writer(
            message.into(),
            theme,
            Box::new(io::stderr()),
            SPINNER_INTERVAL,
        )
    }

    /// Starts a spinner only when `enabled` is `true` (e.g. `!json && !is_agent()`).
    pub(crate) fn start_if(enabled: bool, message: impl Into<String>) -> Self {
        if enabled {
            Self::start(message)
        } else {
            Self { inner: None }
        }
    }

    fn spawn_with_writer(
        message: String,
        theme: Theme,
        writer: Box<dyn Write + Send>,
        interval: Duration,
    ) -> Self {
        if !theme.is_human() || !theme.is_tty {
            return Self { inner: None };
        }
        let started = Instant::now();
        let state = Arc::new((
            Mutex::new(SpinnerState {
                message,
                stopped: false,
            }),
            Condvar::new(),
        ));
        let writer = Arc::new(Mutex::new(writer));

        {
            let st = lock_unpoisoned(&state.0);
            let frame = theme.glyphs.spinner[0];
            write_spinner_frame(&writer, theme, frame, &st.message, Duration::ZERO);
        }

        let state_bg = Arc::clone(&state);
        let writer_bg = Arc::clone(&writer);
        let handle = thread::Builder::new()
            .name("mud-spinner".into())
            .spawn(move || {
                let frames = theme.glyphs.spinner;
                let mut idx = 1usize;
                loop {
                    let msg = {
                        let (lock, cvar) = &*state_bg;
                        let guard = lock_unpoisoned(lock);
                        if guard.stopped {
                            break;
                        }
                        let (guard, _) = cvar
                            .wait_timeout(guard, interval)
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        if guard.stopped {
                            break;
                        }
                        guard.message.clone()
                    };
                    let frame = frames[idx % frames.len()];
                    idx = idx.wrapping_add(1);
                    write_spinner_frame(&writer_bg, theme, frame, &msg, started.elapsed());
                }
            })
            .ok();

        Self {
            inner: Some(SpinnerInner {
                state,
                writer,
                handle,
                started,
            }),
        }
    }

    /// Returns `true` when this spinner is actively animating on a TTY.
    #[cfg(test)]
    pub(crate) const fn is_active(&self) -> bool {
        self.inner.is_some()
    }

    /// Updates the message shown next to the active spinner frame.
    pub(crate) fn set_message(&self, message: impl Into<String>) {
        if let Some(ref inner) = self.inner {
            let mut st = lock_unpoisoned(&inner.state.0);
            st.message = message.into();
        }
    }

    fn stop_and_clear(inner: &mut SpinnerInner) -> Duration {
        {
            let (lock, cvar) = &*inner.state;
            let mut guard = lock_unpoisoned(lock);
            guard.stopped = true;
            cvar.notify_all();
        }
        if let Some(h) = inner.handle.take() {
            let _ = h.join();
        }
        let mut w = lock_unpoisoned(&inner.writer);
        let _ = write!(w, "{ANSI_CLEAR_LINE}");
        let _ = w.flush();
        inner.started.elapsed()
    }

    /// Stops the spinner and clears the line.
    pub(crate) fn finish_clear(mut self) {
        if let Some(ref mut inner) = self.inner {
            let _ = Self::stop_and_clear(inner);
        }
        self.inner = None;
    }
}

impl Drop for Spinner {
    fn drop(&mut self) {
        if let Some(ref mut inner) = self.inner {
            let _ = Self::stop_and_clear(inner);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[derive(Clone)]
    struct SharedBuf(Arc<Mutex<Cursor<Vec<u8>>>>);

    impl SharedBuf {
        fn new() -> Self {
            Self(Arc::new(Mutex::new(Cursor::new(Vec::new()))))
        }

        fn as_string(&self) -> String {
            let g = self.0.lock().unwrap();
            String::from_utf8_lossy(g.get_ref()).into_owned()
        }
    }

    impl Write for SharedBuf {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().write(buf)
        }

        fn flush(&mut self) -> io::Result<()> {
            self.0.lock().unwrap().flush()
        }
    }

    #[test]
    fn mode_precedence_matches_contract() {
        // 1. --agent / MUDROOM_AGENT=1 beats everything (including FORCE_COLOR and tty).
        assert_eq!(
            resolve_output_mode(ModeEnv {
                agent_flag: true,
                force_color: Some("1"),
                is_tty: true,
                ..Default::default()
            }),
            OutputMode::Agent
        );
        assert_eq!(
            resolve_output_mode(ModeEnv {
                mudroom_agent: Some("1"),
                json_flag: true,
                force_color: Some("1"),
                is_tty: true,
                ..Default::default()
            }),
            OutputMode::Agent
        );

        // 2. --json beats FORCE_COLOR and tty.
        assert_eq!(
            resolve_output_mode(ModeEnv {
                json_flag: true,
                force_color: Some("1"),
                is_tty: true,
                ..Default::default()
            }),
            OutputMode::Plain
        );

        // 3. NO_COLOR beats FORCE_COLOR and tty.
        assert_eq!(
            resolve_output_mode(ModeEnv {
                no_color: Some("1"),
                force_color: Some("1"),
                is_tty: true,
                ..Default::default()
            }),
            OutputMode::Plain
        );

        // 4. FORCE_COLOR / CLICOLOR_FORCE overrides TERM=dumb and !tty.
        assert_eq!(
            resolve_output_mode(ModeEnv {
                force_color: Some("1"),
                term: Some("dumb"),
                is_tty: false,
                ..Default::default()
            }),
            OutputMode::Human
        );
        assert_eq!(
            resolve_output_mode(ModeEnv {
                clicolor_force: Some("1"),
                is_tty: false,
                ..Default::default()
            }),
            OutputMode::Human
        );

        // 5. TERM=dumb disables color on tty.
        assert_eq!(
            resolve_output_mode(ModeEnv {
                term: Some("dumb"),
                is_tty: true,
                ..Default::default()
            }),
            OutputMode::Plain
        );

        // 6. Default depends on tty.
        assert_eq!(
            resolve_output_mode(ModeEnv {
                is_tty: true,
                ..Default::default()
            }),
            OutputMode::Human
        );
        assert_eq!(resolve_output_mode(ModeEnv::default()), OutputMode::Plain);
    }

    #[test]
    fn spinner_disabled_on_pipe_and_clears_on_tty_drop() {
        let pipe_buf = SharedBuf::new();
        let sp_pipe = Spinner::spawn_with_writer(
            "Working...".into(),
            Theme::new(OutputMode::Human, true, 80, false),
            Box::new(pipe_buf.clone()),
            Duration::from_millis(10),
        );
        assert!(!sp_pipe.is_active());
        drop(sp_pipe);
        assert!(pipe_buf.as_string().is_empty());

        let tty_buf = SharedBuf::new();
        let sp_tty = Spinner::spawn_with_writer(
            "Working...".into(),
            Theme::new(OutputMode::Human, true, 80, true),
            Box::new(tty_buf.clone()),
            Duration::from_millis(10),
        );
        assert!(sp_tty.is_active());
        sp_tty.set_message("Still working...");
        thread::sleep(Duration::from_millis(25));
        sp_tty.finish_clear();
        let rendered = tty_buf.as_string();
        assert!(rendered.contains("Working..."), "{rendered:?}");
        assert!(rendered.ends_with(ANSI_CLEAR_LINE), "{rendered:?}");
    }

    #[test]
    fn agent_error_serializes_compact_schema() {
        let err = AgentError::from_message("SHA-256 mismatch: expected a, got b", 2);
        let json = err.to_json_compact();
        assert!(!json.contains('\n'));
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(v["ok"], false);
        assert_eq!(v["schema"], AGENT_ERROR_SCHEMA);
        assert_eq!(v["code"], "E_CHECKSUM_MISMATCH");
        assert_eq!(v["category"], "integrity");
        assert_eq!(v["exit_code"], 2);
    }
}
