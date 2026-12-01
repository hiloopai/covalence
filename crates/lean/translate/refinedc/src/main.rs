//! Command-line file and stdin handling for the RefinedC library.
use std::{
    env, fs,
    io::{self, Read},
};
fn run() -> Result<(), String> {
    let args: Vec<_> = env::args().skip(1).collect();
    if args.len() != 1 {
        return Err("usage: refinedc-lean <ANNOTATION-FILE|->".into());
    }
    let source = if args[0] == "-" {
        let mut s = String::new();
        io::stdin()
            .read_to_string(&mut s)
            .map_err(|e| e.to_string())?;
        s
    } else {
        fs::read_to_string(&args[0]).map_err(|e| e.to_string())?
    };
    let output = covalence_lean_translate_refinedc::translate(&source)?;
    print!("{output}");
    Ok(())
}
fn main() {
    if let Err(e) = run() {
        eprintln!("refinedc-lean: {e}");
        std::process::exit(1);
    }
}
