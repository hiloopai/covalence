use covalence_lib_process::local::{self, LocalChild};
use covalence_lib_process::{Argv, Command};

pub(super) fn agent() -> LocalChild {
    sh(include_str!("../agent.sh"))
}

pub(super) fn sh(script: &str) -> LocalChild {
    let mut command = Command::new(Argv::new(["sh", "-c", script]).unwrap());
    // The script invokes sed. Nix provides it through the test runner’s PATH.
    command
        .env
        .insert("PATH".into(), std::env::var("PATH").unwrap());
    local::spawn(&command).unwrap()
}
