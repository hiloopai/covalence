use std::{env, process::Command};

/// Set in the child process.
pub const CHILD: &str = "COVALENCE_KV_S3_TEST_CHILD";

/// Run the test `name` in a child process with an empty home directory, no
/// instance metadata, and require it to pass.
pub fn in_child(name: &str) {
    in_child_with(name, &[]);
}

/// [`in_child`], with `vars` also set.
pub fn in_child_with(name: &str, vars: &[(&str, &str)]) {
    let home = tempfile::tempdir().unwrap();
    let output = Command::new(env::current_exe().unwrap())
        .args([name, "--exact", "--test-threads=1"])
        .env_clear()
        .env(CHILD, "1")
        .env("HOME", home.path())
        .env("AWS_EC2_METADATA_DISABLED", "true")
        .envs(vars.iter().copied())
        .output()
        .unwrap();
    let report = String::from_utf8_lossy(&output.stdout) + String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{report}");
    assert!(report.contains("1 passed"), "{report}");
}
