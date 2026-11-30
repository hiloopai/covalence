//! A native SQLite peer for the explicit Python interoperability test lane.
//!
//! `write DATABASE INPUT` prints a CID; `read DATABASE CID OUTPUT` writes bytes.
//! Exit codes: 0 success, 2 missing block, 3 integrity failure, 1 other failure.

use std::{env, fs, process::ExitCode};

use covalence_cas_sqlite::SqliteCas;
use covalence_cas_trait::{Cas, Error, GetExt, Put};
use covalence_lib_cid::{Blake3, Cid};
use covalence_lib_error::BoxError;

fn run() -> Result<ExitCode, BoxError> {
    let args: Vec<_> = env::args_os().skip(1).collect();
    match args.as_slice() {
        [operation, database, input] if operation == "write" => {
            let data = fs::read(input)?;
            let expected: Cid = Blake3::of(&data).into();
            let store = SqliteCas::open(database)?.into_dyn();
            let cid = store.put(data.into())?;
            if cid != expected {
                return Err("store returned a different CID".into());
            }
            println!("{cid}");
        }
        [operation, database, cid, output] if operation == "read" => {
            let cid: Cid = cid.to_str().ok_or("CID must be UTF-8")?.parse()?;
            let store = SqliteCas::open(database)?.into_dyn();
            match store.get_fact(&cid) {
                Ok(Some(fact)) => fs::write(output, fact.bytes())?,
                Ok(None) => return Ok(ExitCode::from(2)),
                Err(Error::Check { .. } | Error::Mismatch) => return Ok(ExitCode::from(3)),
                Err(error) => return Err(error.into()),
            }
        }
        _ => {
            return Err(
                "usage: storage_peer write DATABASE INPUT | read DATABASE CID OUTPUT".into(),
            );
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn main() -> ExitCode {
    match run() {
        Ok(code) => code,
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}
