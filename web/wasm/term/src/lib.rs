//! FrankenTerm's terminal engine (`frankenterm-term`: the shipped escape
//! parser, terminal state machine and screen model) behind a small C ABI
//! for the browser. No wasm-bindgen; the page calls these exports directly.
//!
//! Exports
//!   alloc(len) -> ptr              buffer for the page to write input into
//!   dealloc(ptr, len)              release it
//!   term_new(cols, rows) -> i32    replace the current terminal (0 = ok)
//!   term_feed(ptr, len) -> i32     advance it with output bytes (0 = ok)
//!   term_screen() -> len           JSON snapshot of the visible screen
//!   term_title() -> len            window title (UTF-8)
//!   out_ptr() -> ptr               where the last screen/title result is
//!   term_bench(ptr, len, n) -> f64 microseconds to parse the bytes n times,
//!                                  each into a fresh terminal
//!
//! There is no `unsafe` code here (beyond `no_mangle` on the exports):
//! `alloc` hands out Rust-owned buffers kept in a registry keyed by address,
//! and the other calls look them up again.

#![deny(unsafe_code)]

use frankenterm_term::color::{ColorAttribute, ColorPalette, SrgbaTuple};
use frankenterm_term::config::GridEngine;
use frankenterm_term::{
    Blink, CellAttributes, Intensity, Terminal, TerminalConfiguration, TerminalSize, Underline,
};
use frankenterm_surface::{CursorShape, CursorVisibility};
use std::cell::RefCell;
use std::collections::HashMap;
use std::fmt::Write as _;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// The configuration FrankenTerm's engine runs with here: its default
/// palette, the shipped default scrollback, the legacy (default) grid.
#[derive(Debug)]
struct SiteConfig;

impl TerminalConfiguration for SiteConfig {
    fn color_palette(&self) -> ColorPalette {
        ColorPalette::default()
    }
    fn scrollback_size(&self) -> usize {
        3500
    }
    fn grid_engine(&self) -> GridEngine {
        // The default when FT_GRID_ENGINE is unset; pinned so the native
        // parity run cannot pick up a developer's environment.
        GridEngine::Legacy
    }
}

const MAX_DIM: u32 = 1000;
/// Bytes per advance_bytes call in the benchmark, like a PTY read.
const BENCH_CHUNK: usize = 64 * 1024;

thread_local! {
    static TERM: RefCell<Option<Terminal>> = const { RefCell::new(None) };
    static BUFS: RefCell<HashMap<usize, Vec<u8>>> = RefCell::new(HashMap::new());
    static OUT: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

pub fn make_terminal(cols: usize, rows: usize) -> Option<Terminal> {
    let size = TerminalSize {
        rows,
        cols,
        pixel_width: cols * 8,
        pixel_height: rows * 16,
        dpi: 96,
    };
    // The caller-drained constructor: no writer thread (wasm has none).
    // Replies to queries (DA, DSR, ...) land in its bounded ring; nobody
    // drains it, so they are dropped once it fills.
    Terminal::new_bounded_output(
        size,
        Arc::new(SiteConfig),
        "FrankenTerm",
        env!("CARGO_PKG_VERSION"),
        Default::default(),
    )
    .ok()
}

// ---------------------------------------------------------------- buffers

#[allow(unsafe_code)] // `no_mangle` only: an exported symbol name
#[no_mangle]
pub extern "C" fn alloc(len: usize) -> *mut u8 {
    let mut buf = vec![0u8; len.max(1)];
    let ptr = buf.as_mut_ptr();
    BUFS.with(|b| b.borrow_mut().insert(ptr as usize, buf));
    ptr
}

#[allow(unsafe_code)] // `no_mangle` only: an exported symbol name
#[no_mangle]
pub extern "C" fn dealloc(ptr: *mut u8, _len: usize) {
    BUFS.with(|b| b.borrow_mut().remove(&(ptr as usize)));
}

/// Run `f` over `len` bytes of a buffer from `alloc`, if `ptr` is one.
fn with_input<R>(ptr: *const u8, len: usize, f: impl FnOnce(&[u8]) -> R) -> Option<R> {
    BUFS.with(|b| {
        let bufs = b.borrow();
        let buf = bufs.get(&(ptr as usize))?;
        Some(f(&buf[..len.min(buf.len())]))
    })
}

fn set_out(bytes: &[u8]) -> usize {
    OUT.with(|o| {
        let mut o = o.borrow_mut();
        o.clear();
        o.extend_from_slice(bytes);
        o.len()
    })
}

#[allow(unsafe_code)] // `no_mangle` only: an exported symbol name
#[no_mangle]
pub extern "C" fn out_ptr() -> *const u8 {
    OUT.with(|o| o.borrow().as_ptr())
}

// ---------------------------------------------------------------- terminal

#[allow(unsafe_code)] // `no_mangle` only: an exported symbol name
#[no_mangle]
pub extern "C" fn term_new(cols: u32, rows: u32) -> i32 {
    if cols == 0 || rows == 0 || cols > MAX_DIM || rows > MAX_DIM {
        return -1;
    }
    match make_terminal(cols as usize, rows as usize) {
        Some(term) => {
            TERM.with(|t| *t.borrow_mut() = Some(term));
            0
        }
        None => -2,
    }
}

#[allow(unsafe_code)] // `no_mangle` only: an exported symbol name
#[no_mangle]
pub extern "C" fn term_feed(ptr: *const u8, len: usize) -> i32 {
    TERM.with(|t| {
        let mut t = t.borrow_mut();
        let Some(term) = t.as_mut() else { return -1 };
        match with_input(ptr, len, |bytes| term.advance_bytes(bytes)) {
            Some(()) => 0,
            None => -2,
        }
    })
}

#[allow(unsafe_code)] // `no_mangle` only: an exported symbol name
#[no_mangle]
pub extern "C" fn term_screen() -> usize {
    let json = TERM.with(|t| t.borrow().as_ref().map(screen_json));
    set_out(json.unwrap_or_default().as_bytes())
}

#[allow(unsafe_code)] // `no_mangle` only: an exported symbol name
#[no_mangle]
pub extern "C" fn term_title() -> usize {
    let title = TERM.with(|t| t.borrow().as_ref().map(|t| t.get_title().to_string()));
    set_out(title.unwrap_or_default().as_bytes())
}

/// Parse `len` bytes `iterations` times, each time into a fresh terminal
/// the size of the current one (120x36 if none), in 64 KiB feeds. Only the
/// feeding is timed. Returns elapsed microseconds, or a negative value for
/// a bad buffer.
#[allow(unsafe_code)] // `no_mangle` only: an exported symbol name
#[no_mangle]
pub extern "C" fn term_bench(ptr: *const u8, len: usize, iterations: u32) -> f64 {
    let (cols, rows) = TERM.with(|t| {
        t.borrow()
            .as_ref()
            .map(|t| {
                let s = t.get_size();
                (s.cols, s.rows)
            })
            .unwrap_or((120, 36))
    });
    let elapsed = with_input(ptr, len, |bytes| {
        let mut total = Duration::ZERO;
        for _ in 0..iterations {
            let Some(mut term) = make_terminal(cols, rows) else {
                return None;
            };
            let start = Instant::now();
            for chunk in bytes.chunks(BENCH_CHUNK) {
                term.advance_bytes(chunk);
            }
            total += start.elapsed();
            drop(term);
        }
        Some(total)
    });
    match elapsed {
        Some(Some(total)) => total.as_secs_f64() * 1e6,
        _ => -1.0,
    }
}

// ---------------------------------------------------------------- snapshot

// Run flags.
const F_BOLD: u32 = 1;
const F_DIM: u32 = 1 << 1;
const F_ITALIC: u32 = 1 << 2;
const F_UNDERLINE: u32 = 1 << 3;
const F_INVERSE: u32 = 1 << 4;
const F_STRIKE: u32 = 1 << 5;
const F_INVISIBLE: u32 = 1 << 6;
const F_OVERLINE: u32 = 1 << 7;
const F_BLINK: u32 = 1 << 8;
/// Underline style (1 single, 2 double, 3 curly, 4 dotted, 5 dashed) in bits 9..12.
const UNDERLINE_SHIFT: u32 = 9;
/// Flags that paint something even on a blank cell.
const F_PAINTS_BLANK: u32 = F_UNDERLINE | F_INVERSE | F_STRIKE | F_OVERLINE;

type Rgb = [u8; 3];

fn rgb(c: SrgbaTuple) -> Rgb {
    let (r, g, b, _) = c.to_srgb_u8();
    [r, g, b]
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Style {
    fg: Option<Rgb>,
    bg: Option<Rgb>,
    ul: Option<Rgb>,
    flags: u32,
}

fn style_of(attrs: &CellAttributes, palette: &ColorPalette) -> Style {
    let mut flags = 0;
    match attrs.intensity() {
        Intensity::Bold => flags |= F_BOLD,
        Intensity::Half => flags |= F_DIM,
        Intensity::Normal => {}
    }
    if attrs.italic() {
        flags |= F_ITALIC;
    }
    let underline = attrs.underline();
    if underline != Underline::None {
        flags |= F_UNDERLINE | ((underline as u32) << UNDERLINE_SHIFT);
    }
    if attrs.reverse() {
        flags |= F_INVERSE;
    }
    if attrs.strikethrough() {
        flags |= F_STRIKE;
    }
    if attrs.invisible() {
        flags |= F_INVISIBLE;
    }
    if attrs.overline() {
        flags |= F_OVERLINE;
    }
    if attrs.blink() != Blink::None {
        flags |= F_BLINK;
    }

    // FrankenTerm's default `bold_brightens_ansi_colors = BrightAndBold`:
    // bold text in ANSI colours 0-7 is drawn with 8-15.
    let mut fg = attrs.foreground();
    if flags & F_BOLD != 0 {
        if let ColorAttribute::PaletteIndex(idx) = fg {
            if idx < 8 {
                fg = ColorAttribute::PaletteIndex(idx + 8);
            }
        }
    }
    let fg = match fg {
        ColorAttribute::Default => None,
        other => Some(rgb(palette.resolve_fg(other))),
    };
    let bg = match attrs.background() {
        ColorAttribute::Default => None,
        other => Some(rgb(palette.resolve_bg(other))),
    };
    let ul = match attrs.underline_color() {
        ColorAttribute::Default => None,
        other => Some(rgb(palette.resolve_fg(other))),
    };
    Style { fg, bg, ul, flags }
}

struct Run {
    x: usize,
    n: usize,
    w: usize,
    text: String,
    style: Style,
    /// A single cell holding a multi-codepoint grapheme.
    cluster: bool,
}

fn push_hex(out: &mut String, c: Rgb) {
    let _ = write!(out, "\"#{:02x}{:02x}{:02x}\"", c[0], c[1], c[2]);
}

fn push_str(out: &mut String, s: &str) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if (c as u32) < 0x20 || c == '\u{7f}' => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

fn push_run(out: &mut String, run: &mut Run, first: &mut bool) {
    if run.style.bg.is_none() && run.style.flags & F_PAINTS_BLANK == 0 {
        while run.n > 0 && run.text.ends_with(' ') {
            run.text.pop();
            run.n -= 1;
        }
        if run.n == 0 {
            return;
        }
    }
    if !*first {
        out.push(',');
    }
    *first = false;
    let _ = write!(out, "{{\"x\":{},\"n\":{},\"w\":{},\"t\":", run.x, run.n, run.w);
    push_str(out, &run.text);
    if let Some(fg) = run.style.fg {
        out.push_str(",\"fg\":");
        push_hex(out, fg);
    }
    if let Some(bg) = run.style.bg {
        out.push_str(",\"bg\":");
        push_hex(out, bg);
    }
    if let Some(ul) = run.style.ul {
        out.push_str(",\"ul\":");
        push_hex(out, ul);
    }
    if run.style.flags != 0 {
        let _ = write!(out, ",\"f\":{}", run.style.flags);
    }
    out.push('}');
}

fn shape_name(shape: CursorShape) -> (&'static str, bool) {
    match shape {
        CursorShape::Default => ("block", false),
        CursorShape::BlinkingBlock => ("block", true),
        CursorShape::SteadyBlock => ("block", false),
        CursorShape::BlinkingUnderline => ("underline", true),
        CursorShape::SteadyUnderline => ("underline", false),
        CursorShape::BlinkingBar => ("bar", true),
        CursorShape::SteadyBar => ("bar", false),
    }
}

/// The visible screen as JSON:
///
/// ```text
/// { cols, rows, title, fg, bg,
///   cursor: { x, y, visible, shape: block|underline|bar, blink, fg, bg },
///   lines: [ [ { x, n, w, t, fg?, bg?, ul?, f? }, ... ], ... ] }
/// ```
///
/// A run is `n` cells of width `w` starting at column `x` sharing one style;
/// `t` holds one code point per cell, except that a cell whose grapheme has
/// several code points is a run of its own (`n` = 1). Absent `fg`/`bg` mean
/// the default colours; colours are resolved through the terminal's palette
/// (including OSC 4/10/11 changes). Blank cells with no visible decoration
/// are omitted. `f` bits: 1 bold, 2 dim, 4 italic, 8 underline, 16 inverse,
/// 32 strikethrough, 64 invisible, 128 overline, 256 blink; bits 9-11 hold
/// the underline style (1 single, 2 double, 3 curly, 4 dotted, 5 dashed).
pub fn screen_json(term: &Terminal) -> String {
    let palette = term.palette();
    let screen = term.screen();
    let rows = screen.physical_rows;
    let cols = screen.physical_cols;
    let cursor = term.cursor_pos();
    let (shape, blink) = shape_name(cursor.shape);

    let mut out = String::with_capacity(rows * 256);
    let _ = write!(out, "{{\"cols\":{cols},\"rows\":{rows},\"title\":");
    push_str(&mut out, term.get_title());
    out.push_str(",\"fg\":");
    push_hex(&mut out, rgb(palette.foreground));
    out.push_str(",\"bg\":");
    push_hex(&mut out, rgb(palette.background));
    let _ = write!(
        out,
        ",\"cursor\":{{\"x\":{},\"y\":{},\"visible\":{},\"shape\":\"{}\",\"blink\":{},\"fg\":",
        cursor.x,
        cursor.y,
        cursor.visibility == CursorVisibility::Visible,
        shape,
        blink
    );
    push_hex(&mut out, rgb(palette.cursor_fg));
    out.push_str(",\"bg\":");
    push_hex(&mut out, rgb(palette.cursor_bg));
    out.push_str("},\"lines\":[");

    let phys = screen.phys_range(&(0..rows as i64));
    for (row, idx) in phys.enumerate() {
        if row > 0 {
            out.push(',');
        }
        out.push('[');
        let mut first = true;
        let mut run: Option<Run> = None;
        for cell in screen.phys_line(idx).visible_cells() {
            let x = cell.cell_index();
            if x >= cols {
                break;
            }
            let w = cell.width().clamp(1, 2);
            let text = match cell.str() {
                "" => " ",
                s => s,
            };
            let style = style_of(cell.attrs(), &palette);
            let blank = text == " " && style.bg.is_none() && style.flags & F_PAINTS_BLANK == 0;
            let cluster = text.chars().nth(1).is_some();
            if let Some(r) = run.as_mut() {
                // Spaces in the run's own style join it (trailing ones are
                // trimmed when the run is written).
                let joins = !cluster
                    && !r.cluster
                    && r.style == style
                    && r.w == w
                    && r.x + r.n * r.w == x;
                if joins {
                    r.n += 1;
                    r.text.push_str(text);
                    continue;
                }
                push_run(&mut out, r, &mut first);
                run = None;
            }
            if !blank {
                run = Some(Run {
                    x,
                    n: 1,
                    w,
                    text: text.to_string(),
                    style,
                    cluster,
                });
            }
        }
        if let Some(mut r) = run.take() {
            push_run(&mut out, &mut r, &mut first);
        }
        out.push(']');
    }
    out.push_str("]}");
    out
}
