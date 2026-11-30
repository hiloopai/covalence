#[cfg(target_os = "linux")]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    use covalence_cas_mount::{
        memory::Memory,
        service::{serve, stop_fd},
    };
    use std::{os::fd::AsFd, path::Path, sync::Arc};

    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let [mount, socket, uid, gid] = args.as_slice() else {
        return Err("usage: casfs-volatile MOUNT SOCKET UID GID".into());
    };
    let stop = stop_fd()?;
    serve(
        Arc::new(Memory::new(true)),
        Path::new(mount),
        Path::new(socket),
        uid.to_str().ok_or("invalid uid")?.parse()?,
        gid.to_str().ok_or("invalid gid")?.parse()?,
        1,
        stop.as_fd(),
    )?;
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn main() -> std::process::ExitCode {
    eprintln!("casfs-volatile requires Linux");
    std::process::ExitCode::FAILURE
}
