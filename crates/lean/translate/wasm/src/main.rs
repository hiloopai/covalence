//! `wasm-lean`: decode a WebAssembly 3.0 binary (or text, via the `wat` crate)
//! with `wasmparser` and emit Lean source that defines
//! `def testModule : Silmaril.Wasm.Module := ...` in Silmaril's Core 3.0 syntax
//! (`Silmaril/Wasm/{Types,Ops,Instructions,Modules}.lean`).
//!
//! Anything outside the Core 3.0 syntax (threads, legacy exceptions, stack
//! switching, custom descriptors, ...) is rejected with
//! `UNSUPPORTED: <what>` on stderr and exit code 3; it is never dropped.
//! Malformed binaries exit with `MALFORMED: <why>` and code 2.
//!
//! Usage:
//!   wasm-lean [--main] [--wat] <input.wasm|input.wat|-> [-o out.lean]
//!   wasm-lean --ns NAME <input> [-o out.lean]   (header-less fragment defining NAME.testModule)
//!   wasm-lean wat2wasm <input.wat> -o <out.wasm>
//!   wasm-lean exports <input.wasm|input.wat>   (JSON signatures of function exports)

mod emit;

use std::process::ExitCode;

#[derive(Debug)]
pub enum Error {
    Unsupported(String),
    Malformed(String),
}

impl From<wasmparser::BinaryReaderError> for Error {
    fn from(e: wasmparser::BinaryReaderError) -> Self {
        Error::Malformed(e.to_string())
    }
}

pub type Result<T> = std::result::Result<T, Error>;

fn usage() -> ExitCode {
    eprintln!(
        "usage: wasm-lean [--main] [--wat] [--ns NAME] <input.wasm|input.wat|-> [-o out.lean]\n       wasm-lean wat2wasm <input.wat> -o <out.wasm>\n       wasm-lean exports <input.wasm|input.wat>"
    );
    ExitCode::from(64)
}

fn read_input(path: &str) -> std::io::Result<Vec<u8>> {
    if path == "-" {
        use std::io::Read;
        let mut v = Vec::new();
        std::io::stdin().read_to_end(&mut v)?;
        Ok(v)
    } else {
        std::fs::read(path)
    }
}

/// Binary input is used as is; anything else is parsed as WebAssembly text.
fn to_binary(bytes: Vec<u8>, force_wat: bool, path: &str) -> std::result::Result<Vec<u8>, String> {
    if !force_wat && bytes.starts_with(b"\0asm") {
        return Ok(bytes);
    }
    let p = wat::Parser::new();
    p.parse_bytes(Some(std::path::Path::new(path)), &bytes)
        .map(|c| c.into_owned())
        .map_err(|e| e.to_string())
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut with_main = false;
    let mut force_wat = false;
    let mut out: Option<String> = None;
    let mut input: Option<String> = None;
    let mut wat2wasm = false;
    let mut exports = false;
    let mut ns: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--main" => with_main = true,
            "--wat" => force_wat = true,
            "wat2wasm" if i == 0 => wat2wasm = true,
            "exports" if i == 0 => exports = true,
            "--ns" => {
                i += 1;
                match args.get(i) {
                    Some(n) => ns = Some(n.clone()),
                    None => return usage(),
                }
            }
            "-o" => {
                i += 1;
                match args.get(i) {
                    Some(o) => out = Some(o.clone()),
                    None => return usage(),
                }
            }
            "-h" | "--help" => return usage(),
            a if input.is_none() => input = Some(a.to_string()),
            _ => return usage(),
        }
        i += 1;
    }
    let Some(input) = input else { return usage() };
    let bytes = match read_input(&input) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("error: cannot read {input}: {e}");
            return ExitCode::from(66);
        }
    };
    let binary = match to_binary(bytes, force_wat, &input) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("MALFORMED: text parse error: {e}");
            return ExitCode::from(2);
        }
    };
    if wat2wasm {
        let Some(out) = out else { return usage() };
        if let Err(e) = std::fs::write(&out, &binary) {
            eprintln!("error: cannot write {out}: {e}");
            return ExitCode::from(73);
        }
        return ExitCode::SUCCESS;
    }
    let result = if exports {
        emit::exports_json(&binary).map(|j| j + "\n")
    } else {
        emit::module_to_lean(&binary, with_main && ns.is_none(), ns.as_deref())
    };
    let lean = match result {
        Ok(s) => s,
        Err(Error::Unsupported(what)) => {
            eprintln!("UNSUPPORTED: {what}");
            return ExitCode::from(3);
        }
        Err(Error::Malformed(why)) => {
            eprintln!("MALFORMED: {why}");
            return ExitCode::from(2);
        }
    };
    match out {
        Some(o) => {
            if let Err(e) = std::fs::write(&o, lean) {
                eprintln!("error: cannot write {o}: {e}");
                return ExitCode::from(73);
            }
        }
        None => print!("{lean}"),
    }
    ExitCode::SUCCESS
}
