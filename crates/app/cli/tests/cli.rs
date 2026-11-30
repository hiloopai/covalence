use std::{ffi::OsStr, process::Command};

const COV: &str = env!("CARGO_BIN_EXE_cov");
const COG: &str = env!("CARGO_BIN_EXE_cog");

fn stdout(bin: impl AsRef<OsStr>, args: &[&str]) -> String {
    let output = Command::new(&bin).args(args).output().unwrap();
    assert!(
        output.status.success(),
        "{:?} {args:?} failed: {}",
        bin.as_ref(),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

#[test]
fn version() {
    for flag in ["--version", "-V"] {
        assert_eq!(
            stdout(COV, &[flag]),
            concat!("cov ", env!("CARGO_PKG_VERSION"), "\n")
        );
        assert_eq!(
            stdout(COG, &[flag]),
            concat!("cog ", env!("CARGO_PKG_VERSION"), "\n")
        );
    }
}

#[test]
fn help() {
    assert!(stdout(COV, &["--help"]).contains("git"));
    // Rust doc comments on the parsers stay out of the help.
    assert!(stdout(COV, &["--help"]).starts_with("Usage: cov"));
    assert_eq!(stdout(COV, &["help"]), stdout(COV, &["--help"]));
    assert_eq!(
        stdout(COV, &["help", "git"]),
        stdout(COV, &["git", "--help"])
    );
}

#[test]
fn cog_is_cov_git() {
    let cog = stdout(COG, &["--help"]);
    assert_eq!(
        cog.replace("Usage: cog", "Usage: cov git"),
        stdout(COV, &["git", "--help"])
    );
}
