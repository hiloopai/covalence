//! Example driver for a scoped comparison of local storage layouts.

#[cfg(unix)]
mod bench;
#[cfg(unix)]
mod segment;
#[cfg(unix)]
mod sqlite;

#[cfg(unix)]
fn main() -> anyhow::Result<()> {
    bench::run()
}

#[cfg(not(unix))]
fn main() {
    eprintln!("the SQLite append-log experiment requires Unix");
    std::process::exit(1);
}
