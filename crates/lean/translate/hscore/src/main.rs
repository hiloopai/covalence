//! `hscore-lean [--deep] [--allow-partial] [-o OUT.lean] INPUT.json`

use covalence_lean_translate_hscore::{ast, emit, profile};
use std::process::ExitCode;

const USAGE: &str = "usage: hscore-lean [--deep] [--allow-partial] [-o OUT.lean] INPUT.json";

fn main() -> ExitCode {
    let mut deep = false;
    let mut allow_partial = false;
    let mut out: Option<String> = None;
    let mut input: Option<String> = None;
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--deep" => deep = true,
            "--allow-partial" => allow_partial = true,
            "-o" => out = args.next(),
            "-h" | "--help" => {
                println!("{USAGE}");
                return ExitCode::SUCCESS;
            }
            _ if input.is_none() => input = Some(a),
            _ => {
                eprintln!("{USAGE}");
                return ExitCode::from(2);
            }
        }
    }
    let Some(input) = input else {
        eprintln!("{USAGE}");
        return ExitCode::from(2);
    };
    let text = match std::fs::read_to_string(&input) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("{input}: {e}");
            return ExitCode::FAILURE;
        }
    };
    let module = match ast::Module::from_json(&text) {
        Ok(m) => m,
        Err(e) => {
            eprintln!("{input}: {e}");
            return ExitCode::FAILURE;
        }
    };
    let diags = profile::check(&module, profile::CheckOptions { allow_partial });
    if !diags.is_empty() {
        for d in &diags {
            eprintln!("{input}: outside the translatable fragment: {d:?}");
        }
        return ExitCode::FAILURE;
    }
    let lean = emit::module(&module, emit::EmitOptions { deep });
    match out {
        Some(path) => {
            if let Err(e) = std::fs::write(&path, lean) {
                eprintln!("{path}: {e}");
                return ExitCode::FAILURE;
            }
        }
        None => print!("{lean}"),
    }
    ExitCode::SUCCESS
}
