//! Native twin of the WebAssembly module, for `parity.ts`.
//!
//! Reads a JSON array of `{"op": "...", "request": {...}}` from stdin and writes
//! the response `api::handle` gives for each, one compact JSON object per line:
//! the same function the WebAssembly exports call, compiled for the host
//! instead. Responses are written verbatim, so they can be compared byte for
//! byte with what the module returns.

use std::io::{Read, Write};

use serde::Deserialize;
use serde_json::Value;

#[derive(Deserialize)]
struct Call {
    op: String,
    request: Value,
}

fn main() -> std::process::ExitCode {
    let mut input = String::new();
    if let Err(err) = std::io::stdin().read_to_string(&mut input) {
        eprintln!("ft-site-engine-native: reading stdin: {err}");
        return std::process::ExitCode::FAILURE;
    }
    let calls: Vec<Call> = match serde_json::from_str(&input) {
        Ok(calls) => calls,
        Err(err) => {
            eprintln!("ft-site-engine-native: stdin is not a JSON array of calls: {err}");
            return std::process::ExitCode::FAILURE;
        }
    };
    let mut out = String::new();
    for call in &calls {
        let request = call.request.to_string();
        out.push_str(&ft_site_engine::api::handle_named(&call.op, request.as_bytes()));
        out.push('\n');
    }
    let mut stdout = std::io::stdout().lock();
    if stdout.write_all(out.as_bytes()).and_then(|()| stdout.flush()).is_err() {
        return std::process::ExitCode::FAILURE;
    }
    std::process::ExitCode::SUCCESS
}
