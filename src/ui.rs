//! Everything that makes it look nice.

use std::fmt::Write as _;
use std::io::{IsTerminal, Write as _};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::OnceLock;
use std::thread::sleep;
use std::time::Duration;

use console::Term;
use indicatif::{ProgressBar, ProgressState, ProgressStyle};
use inquire::ui::{Attributes, Color, RenderConfig, StyleSheet, Styled};

use crate::model::Service;
use crate::net::pause_left;

pub type Rgb = (u8, u8, u8);
const TICK: Duration = Duration::from_millis(50);
const RED: Rgb = (255, 99, 110);
const AMBER: Rgb = (255, 190, 92);
const GREY: Rgb = (138, 134, 150);

#[derive(Clone, Copy, PartialEq)]
enum Depth {
    None,
    Palette,
    True,
}

static DEPTH: OnceLock<Depth> = OnceLock::new();
static STILL: AtomicBool = AtomicBool::new(false);
static UNATTENDED: AtomicBool = AtomicBool::new(false);

pub fn init(still: bool) {
    // Asking for the features also switches on escape codes in older Windows consoles.
    let supported = [Term::stdout(), Term::stderr()].iter().all(|t| t.features().colors_supported() && t.is_term());
    let env = |name: &str| std::env::var(name).unwrap_or_default();
    let depth = if !supported || !env("NO_COLOR").is_empty() {
        Depth::None
    } else if matches!(env("COLORTERM").as_str(), "truecolor" | "24bit")
        || !env("WT_SESSION").is_empty()
        || cfg!(windows)
        || matches!(env("TERM_PROGRAM").as_str(), "iTerm.app" | "vscode" | "WezTerm" | "ghostty")
    {
        Depth::True
    } else {
        Depth::Palette
    };
    let _ = DEPTH.set(depth);
    STILL.store(still || !supported, Ordering::Relaxed);

    let rgb = |(r, g, b): Rgb| Color::Rgb { r, g, b };
    let mut theme = RenderConfig::empty();
    if depth == Depth::True {
        let accent = StyleSheet::new().with_fg(rgb(Service::Spotify.color()));
        theme = RenderConfig::default_colored()
            .with_help_message(StyleSheet::new().with_fg(rgb(GREY)))
            .with_answer(accent.with_attr(Attributes::BOLD))
            .with_selected_option(Some(accent));
    } else if depth == Depth::Palette {
        theme = RenderConfig::default_colored();
    }
    theme.unhighlighted_option_prefix = Styled::new("   ");
    theme.error_message.prefix = Styled::new("  !");
    inquire::set_global_render_config(
        theme
            .with_prompt_prefix(Styled::new("  ?"))
            .with_answered_prompt_prefix(Styled::new("  ✔"))
            .with_highlighted_option_prefix(Styled::new("  ❯"))
            .with_scroll_up_prefix(Styled::new("  ↑"))
            .with_scroll_down_prefix(Styled::new("  ↓"))
            .with_selected_checkbox(Styled::new("◉"))
            .with_unselected_checkbox(Styled::new("○")),
    );
}

/// Never ask anything: a scheduled run can have a console with nobody behind it.
pub fn unattended() {
    UNATTENDED.store(true, Ordering::Relaxed);
}

/// Whether there is someone to ask questions.
pub fn interactive() -> bool {
    !UNATTENDED.load(Ordering::Relaxed)
        && std::io::stdin().is_terminal() && std::io::stderr().is_terminal() && std::io::stdout().is_terminal()
}

pub fn paint(text: &str, (r, g, b): Rgb) -> String {
    match DEPTH.get().copied().unwrap_or(Depth::None) {
        Depth::None => text.to_string(),
        Depth::True => format!("\x1b[38;2;{r};{g};{b}m{text}\x1b[39m"),
        Depth::Palette => {
            let step = |c: u8| (u16::from(c) * 5 + 127) / 255;
            format!("\x1b[38;5;{}m{text}\x1b[39m", 16 + 36 * step(r) + 6 * step(g) + step(b))
        }
    }
}

pub fn bold(text: &str) -> String {
    match DEPTH.get() {
        None | Some(Depth::None) => text.to_string(),
        _ => format!("\x1b[1m{text}\x1b[22m"),
    }
}

pub fn dim(text: &str) -> String {
    paint(text, GREY)
}

pub fn brand(service: Service) -> String {
    bold(&paint(&service.to_string(), service.color()))
}

fn mix(a: Rgb, b: Rgb, t: f32) -> Rgb {
    let t = t.clamp(0.0, 1.0);
    let channel = |a: u8, b: u8| (f32::from(a) + (f32::from(b) - f32::from(a)) * t).round() as u8;
    (channel(a.0, b.0), channel(a.1, b.1), channel(a.2, b.2))
}

/// One line fading from `a` to `b`, with a highlight at column `glint` and
/// nothing drawn from column `end` on.
fn gradient(line: &str, a: Rgb, b: Rgb, glint: f32, end: usize) -> String {
    let width = line.chars().count().max(2);
    let mut out = String::new();
    for (i, c) in line.chars().enumerate() {
        if i >= end || c == ' ' {
            out.push(' ');
            continue;
        }
        let base = mix(a, b, i as f32 / (width - 1) as f32);
        let shine = (1.0 - (i as f32 - glint).abs() / 4.0).max(0.0) * 0.8;
        out.push_str(&paint(c.encode_utf8(&mut [0; 4]), mix(base, (255, 255, 255), shine)));
    }
    out
}

const LOGO: [[&str; 3]; 11] = [
    ["┌┐┌", "│││", "┘└┘"],
    ["┬ ┬", "│ │", "└─┘"],
    ["┬  ", "│  ", "┴─┘"],
    ["┬  ", "│  ", "┴─┘"],
    ["┌─┐", "│  ", "└─┘"],
    ["┌─┐", "│ │", "└─┘"],
    ["┌┐┌", "│││", "┘└┘"],
    ["┬  ┬", "└┐┌┘", " └┘ "],
    ["┌─┐", "├┤ ", "└─┘"],
    ["┬─┐", "├┬┘", "┴└─"],
    ["┌┬┐", " │ ", " ┴ "],
];

pub fn logo(a: Rgb, b: Rgb) {
    let rows: Vec<String> = (0..3).map(|row| LOGO.iter().map(|letter| letter[row]).collect()).collect();
    let width = rows[0].chars().count();
    let draw = |glint: f32, end: usize| {
        let mut frame = String::new();
        for row in &rows {
            let _ = writeln!(frame, "  {}", gradient(row, a, b, glint, end));
        }
        print!("{frame}");
        let _ = std::io::stdout().flush();
    };
    println!();
    if !STILL.load(Ordering::Relaxed) && usize::from(Term::stdout().size().1) > width + 2 {
        // Drawn in, then a glint runs across.
        for column in (0..width * 2 + 8).step_by(2) {
            draw(if column < width { column as f32 } else { (column - width) as f32 }, column);
            sleep(Duration::from_millis(16));
            print!("\x1b[3A");
        }
    }
    draw(-99.0, width);
    println!();
}

pub fn done(text: &str) {
    println!("  {} {text}", paint("✔", Service::Spotify.color()));
}

pub fn note(text: &str) {
    println!("  {} {}", dim("·"), dim(text));
}

/// For the desktop app, which has no terminal to show warnings in.
pub static WARNINGS: std::sync::OnceLock<fn(&str)> = std::sync::OnceLock::new();

pub fn warn(text: &str) {
    if let Some(show) = WARNINGS.get() {
        return show(text);
    }
    println!("  {} {text}", paint("!", AMBER));
}

pub fn fail(text: &str) {
    eprintln!("  {} {text}", paint("✘", RED));
}

fn spinner_frame(state: &ProgressState, w: &mut dyn std::fmt::Write) {
    const FRAMES: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
    let t = state.elapsed().as_secs_f32();
    let color = mix(Service::Spotify.color(), Service::Deezer.color(), (t * 2.0).sin() * 0.5 + 0.5);
    let _ = w.write_str(&paint(FRAMES[(t * 12.0) as usize % FRAMES.len()], color));
}

fn pause_note(_: &ProgressState, w: &mut dyn std::fmt::Write) {
    if let left @ 1.. = pause_left() {
        let _ = w.write_str(&paint(&t!("  rate limit, back in {}s", left), AMBER));
    }
}

/// Rows with a bar behind each name.
pub fn chart(title: &str, rows: &[(String, usize)], color: Rgb) {
    const WIDTH: usize = 28;
    let Some(most) = rows.iter().map(|r| r.1).max().filter(|m| *m > 0) else { return };
    let wide = |t: &str| console::measure_text_width(t);
    let names: Vec<_> = rows.iter().map(|(name, _)| console::truncate_str(name, 26, "…")).collect();
    let left = names.iter().map(|n| wide(n)).max().unwrap_or(0);
    println!("\n  {}", bold(title));
    for (name, (_, n)) in names.iter().zip(rows) {
        // In half blocks, and never nothing at all.
        let halves = (n * WIDTH * 2).div_ceil(most);
        let bar = format!("{}{}", "━".repeat(halves / 2), if halves % 2 == 1 { "╸" } else { "" });
        println!("   {name}{} {} {}", " ".repeat(left - wide(name)), paint(&bar, color), dim(&n.to_string()));
    }
}

/// Clears itself when dropped, also when an error cuts the work short.
pub struct Live(ProgressBar);

impl Drop for Live {
    fn drop(&mut self) {
        self.0.finish_and_clear();
    }
}

impl Live {
    pub fn spinner(text: &str) -> Self {
        let bar = ProgressBar::new_spinner().with_message(text.to_string());
        bar.set_style(
            ProgressStyle::with_template("  {spin} {msg}{pause}")
                .expect("valid template")
                .with_key("spin", spinner_frame)
                .with_key("pause", pause_note),
        );
        bar.enable_steady_tick(TICK);
        Live(bar)
    }

    /// Nothing at all, for when there is a question on screen.
    pub fn quiet() -> Self {
        Live(ProgressBar::hidden())
    }

    /// The conversion bar: a gradient between both services with a wave running through.
    pub fn bar(name: &str, len: usize, from: Service, to: Service, tally: Arc<Tally>) -> Self {
        const WIDTH: usize = 30;
        let wave = move |state: &ProgressState, w: &mut dyn std::fmt::Write| {
            let filled = (state.fraction() * WIDTH as f32).round() as usize;
            let glint = (state.elapsed().as_secs_f32() * 22.0) % (WIDTH as f32 + 14.0) - 4.0;
            let done = gradient(&"━".repeat(WIDTH), from.color(), to.color(), glint, filled);
            let _ = w.write_str(done.trim_end_matches(' '));
            let _ = w.write_str(&paint(&"─".repeat(WIDTH - filled.min(WIDTH)), (70, 66, 82)));
        };
        let count = move |_: &ProgressState, w: &mut dyn std::fmt::Write| {
            let (found, open) = (tally.found.load(Ordering::Relaxed), tally.open.load(Ordering::Relaxed));
            let _ = write!(w, "{}", paint(&format!("✔ {found}"), Service::Spotify.color()));
            if open > 0 {
                let _ = write!(w, " {}", paint(&format!("? {open}"), AMBER));
            }
        };
        let bar = ProgressBar::new(len as u64).with_prefix(name.to_string());
        bar.set_style(
            ProgressStyle::with_template("  {spin} {prefix}\n    {wave} {pos}/{len}  {count}{pause}\n    {wide_msg}")
                .expect("valid template")
                .with_key("spin", spinner_frame)
                .with_key("pause", pause_note)
                .with_key("wave", wave)
                .with_key("count", count),
        );
        bar.enable_steady_tick(TICK);
        Live(bar)
    }

    pub fn step(&self, by: usize, message: &str) {
        self.0.set_message(dim(message));
        self.0.inc(by as u64);
    }
}

/// Running counts next to the bar.
#[derive(Default)]
pub struct Tally {
    pub found: AtomicUsize,
    /// Unsure or not found.
    pub open: AtomicUsize,
}
