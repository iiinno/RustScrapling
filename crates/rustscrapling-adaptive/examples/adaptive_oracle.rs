//! Rust side of the G-06 random adaptive oracle comparison.
//!
//! Reads the case payloads written by `oracle/gen_adaptive_random.py`,
//! reproduces the observations of `fixtures/adaptive_random_*.json` and
//! writes them as JSON so the generator's `run`/`compare` step can diff
//! them against the pinned upstream Scrapling v0.5 dump.
//!
//! Usage: `adaptive_oracle <cases.json> <out.json>`

#[path = "../tests/support/adaptive_cases.rs"]
mod adaptive_cases;

use std::process::ExitCode;

use serde_json::Value;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.len() != 2 {
        eprintln!("usage: adaptive_oracle <cases.json> <out.json>");
        return ExitCode::FAILURE;
    }
    match run(&args[0], &args[1]) {
        Ok(count) => {
            println!("adaptive_oracle: {count} cases");
            ExitCode::SUCCESS
        }
        Err(message) => {
            eprintln!("adaptive_oracle: {message}");
            ExitCode::FAILURE
        }
    }
}

fn run(input: &str, output: &str) -> Result<usize, String> {
    let text = std::fs::read_to_string(input).map_err(|error| format!("{input}: {error}"))?;
    let data: Value = serde_json::from_str(&text).map_err(|error| format!("{input}: {error}"))?;
    let cases = data
        .get("cases")
        .and_then(Value::as_array)
        .ok_or_else(|| format!("{input}: cases array missing"))?;
    let mut observed = Vec::with_capacity(cases.len());
    for case in cases {
        observed.push(adaptive_cases::run_case(case)?);
    }
    let document = serde_json::json!({ "cases": observed });
    let encoded = serde_json::to_string(&document).map_err(|error| error.to_string())?;
    std::fs::write(output, encoded).map_err(|error| format!("{output}: {error}"))?;
    Ok(cases.len())
}
