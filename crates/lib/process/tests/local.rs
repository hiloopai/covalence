//! Process groups and limits with real processes.
#![cfg(all(unix, feature = "host"))]

use std::{io::ErrorKind, time::Duration};

use covalence_lib_process::{Argv, Child, Command, Exit, Limits, local, run};
use futures_util::AsyncReadExt as _;
use tokio::time::{sleep, timeout};

const LIMITS: Limits = Limits {
    time: Duration::from_secs(20),
    output: 1 << 20,
};

fn sh(script: &str) -> Command {
    let mut command = Command::new(Argv::new(["sh", "-c", script]).unwrap());
    let path = std::env::var("PATH").unwrap();
    command.env.insert("PATH".into(), path);
    command
}

fn alive(pid: &str) -> bool {
    let pid = pid
        .trim()
        .parse()
        .ok()
        .and_then(rustix::process::Pid::from_raw);
    rustix::process::test_kill_process(pid.unwrap()).is_ok()
}

async fn gone(pid: &str) {
    while alive(pid) {
        sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn output_is_kept_up_to_the_limit_and_the_rest_is_drained() {
    let limits = Limits {
        output: 1000,
        ..LIMITS
    };
    let script = "head -c 300000 /dev/zero; echo problem >&2; exit 3";
    let output = run(local::spawn(&sh(script)).unwrap(), b"", limits)
        .await
        .unwrap();
    assert_eq!(output.exit, Exit::Code(3));
    assert_eq!(output.stdout, [0; 1000]);
    assert_eq!(output.stderr, b"problem\n");
    assert!(output.truncated);
}

#[tokio::test]
async fn large_input_does_not_deadlock_and_can_go_unread() {
    let input = vec![b'x'; 1 << 20];
    let output = run(local::spawn(&sh("cat")).unwrap(), &input, LIMITS)
        .await
        .unwrap();
    assert!(output.stdout == input && !output.truncated);
    let output = run(local::spawn(&sh("exit 0")).unwrap(), &input, LIMITS)
        .await
        .unwrap();
    assert_eq!(output.exit, Exit::Code(0));
}

#[tokio::test]
async fn only_the_given_environment_reaches_the_process() {
    let mut command = Command::new(Argv::new(["env"]).unwrap());
    command.env.insert("ONLY".into(), "this".into());
    command.cwd = Some("/".parse().unwrap());
    let output = run(local::spawn(&command).unwrap(), b"", LIMITS)
        .await
        .unwrap();
    assert_eq!(output.stdout, b"ONLY=this\n");
    let missing = Command::new(Argv::new(["no-such-program"]).unwrap());
    assert_eq!(
        local::spawn(&missing).err().unwrap().kind(),
        ErrorKind::NotFound
    );
}

#[tokio::test]
async fn relative_programs_start_from_the_working_directory() {
    use std::os::unix::fs::PermissionsExt as _;

    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("tool");
    std::fs::write(&file, "#!/bin/sh\necho found").unwrap();
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o700)).unwrap();
    for (program, path) in [("./tool", "/nowhere"), ("tool", ".")] {
        let mut command = Command::new(Argv::new([program]).unwrap());
        command.cwd = Some(directory.path().to_str().unwrap().parse().unwrap());
        command.env.insert("PATH".into(), path.into());
        let output = run(local::spawn(&command).unwrap(), b"", LIMITS);
        assert_eq!(output.await.unwrap().stdout, b"found\n");
    }
}

#[tokio::test]
async fn running_out_of_time_ends_the_whole_group() {
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("pid");
    let script = format!("sleep 300 & echo $! > {}; wait", file.display());
    let limits = Limits {
        time: Duration::from_secs(1),
        ..LIMITS
    };
    let error = run(local::spawn(&sh(&script)).unwrap(), b"", limits)
        .await
        .unwrap_err();
    assert_eq!(error.kind(), ErrorKind::TimedOut);
    let pid = std::fs::read_to_string(file).unwrap();
    timeout(LIMITS.time, gone(&pid))
        .await
        .expect("the background process survived");
}

#[tokio::test]
async fn a_background_process_does_not_hold_up_the_result() {
    let output = run(local::spawn(&sh("sleep 5 & echo $!")).unwrap(), b"", LIMITS);
    let output = timeout(Duration::from_secs(4), output)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(output.exit, Exit::Code(0));
    assert!(alive(str::from_utf8(&output.stdout).unwrap()));
}

#[tokio::test]
async fn kill_wait_and_drop_agree_about_the_end() {
    let mut child = local::spawn(&sh("sleep 300")).unwrap();
    assert!(child.pipes().is_some() && child.pipes().is_none());
    assert!(
        timeout(Duration::from_millis(50), child.wait())
            .await
            .is_err()
    );
    child.kill().await.unwrap();
    assert_eq!(child.wait().await.unwrap(), Exit::Killed);
    child.kill().await.unwrap();

    let mut child = local::spawn(&sh("echo $$; exec sleep 300")).unwrap();
    let mut stdout = child.pipes().unwrap().stdout;
    let mut pid = [0; 16];
    let read = stdout.read(&mut pid).await.unwrap();
    let pid = str::from_utf8(&pid[..read]).unwrap();
    assert!(alive(pid));
    drop(child);
    timeout(LIMITS.time, gone(pid))
        .await
        .expect("the dropped process survived");
}
