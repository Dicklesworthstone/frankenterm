//! ft-term-native [cols] [rows] [bench <iterations>] < bytes
//!
//! Feeds stdin to a fresh FrankenTerm terminal in one `advance_bytes` call
//! (the call `term_feed` makes) and prints `screen_json` (the function
//! `term_screen` returns), so the output can be compared byte for byte with
//! the wasm module's. With `bench N`, instead parses stdin N times, each into
//! a fresh terminal in 64 KiB feeds like `term_bench`, and prints
//! `<bytes> <iterations> <microseconds> <MB/s>`.

use std::io::{Read, Write};
use std::time::{Duration, Instant};

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let num = |i: usize, default: usize| -> usize {
        args.get(i).and_then(|s| s.parse().ok()).unwrap_or(default)
    };
    let cols = num(1, 120);
    let rows = num(2, 36);
    let mut input = Vec::new();
    std::io::stdin().read_to_end(&mut input).expect("read stdin");

    if args.get(3).map(String::as_str) == Some("bench") {
        let iterations = num(4, 5) as u32;
        let mut total = Duration::ZERO;
        for _ in 0..iterations {
            let mut term = ft_term_wasm::make_terminal(cols, rows).expect("terminal");
            let start = Instant::now();
            for chunk in input.chunks(64 * 1024) {
                term.advance_bytes(chunk);
            }
            total += start.elapsed();
        }
        let us = total.as_secs_f64() * 1e6;
        let mbps = (input.len() as f64 * iterations as f64) / us;
        println!("{} {} {:.0} {:.1}", input.len(), iterations, us, mbps);
        return;
    }

    let mut term = ft_term_wasm::make_terminal(cols, rows).expect("terminal");
    term.advance_bytes(&input);
    let json = ft_term_wasm::screen_json(&term);
    std::io::stdout().write_all(json.as_bytes()).expect("write");
}
