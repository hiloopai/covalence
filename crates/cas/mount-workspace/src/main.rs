#[cfg(target_os = "linux")]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    use std::os::fd::AsFd as _;
    let stop = covalence_cas_mount::service::stop_fd()?;
    covalence_cas_mount_workspace::run_driver(std::env::args_os().skip(1), stop.as_fd())
}

#[cfg(not(target_os = "linux"))]
fn main() -> std::process::ExitCode {
    eprintln!("casfs-workspace requires Linux");
    std::process::ExitCode::FAILURE
}
