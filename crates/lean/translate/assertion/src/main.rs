//! Translate assertion input through the library IR and selected Lean backend.
use covalence_lean_translate_assertion::{Mode, Syntax, lower, parse};
use covalence_proof_ir::Backend;
use std::{
    env, fs,
    io::{self, Read},
};
fn run() -> Result<(), String> {
    let args: Vec<_> = env::args().skip(1).collect();
    if args.len() != 3 {
        return Err("usage: assertion-lean <acsl|cn> <assertion|contract> <FILE|->".into());
    }
    let syntax = match args[0].as_str() {
        "acsl" => Syntax::Acsl,
        "cn" => Syntax::Cn,
        _ => return Err("expected acsl or cn".into()),
    };
    let mode = match args[1].as_str() {
        "assertion" => Mode::Assertion,
        "contract" => Mode::Contract,
        _ => return Err("expected assertion or contract".into()),
    };
    let source = if args[2] == "-" {
        let mut s = String::new();
        io::stdin()
            .read_to_string(&mut s)
            .map_err(|e| e.to_string())?;
        s
    } else {
        fs::read_to_string(&args[2]).map_err(|e| e.to_string())?
    };
    let contract = parse(&source, syntax, mode).map_err(|e| e.to_string())?;
    let module = lower(&contract, mode).map_err(|e| e.to_string())?;
    let output = covalence_lean_emit::Lean::default()
        .emit(&module)
        .map_err(|e| e.to_string())?;
    print!("{output}");
    Ok(())
}
fn main() {
    if let Err(e) = run() {
        eprintln!("assertion-lean: {e}");
        std::process::exit(1);
    }
}
