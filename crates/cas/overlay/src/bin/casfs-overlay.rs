#![deny(missing_docs)]

//! Run a process in an OverlayFS workspace and export its snapshot.

#[cfg(target_os = "linux")]
fn main() -> Result<(), covalence_lib_error::BoxError> {
    use std::ffi::OsString;
    use std::fs;
    use std::io;
    use std::path::PathBuf;
    use std::process::Command;

    use covalence_cas_memory::MemoryCas;
    use covalence_cas_overlay::{Base, SpecialFiles, Workspace};
    use covalence_cas_trait::Cas;
    use covalence_cas_vfs::host::{import_dir, restore};
    use covalence_lib_cli::clap::{self, Parser};

    /// Run a command in a Linux workspace backed by a Composefs base.
    #[derive(Parser)]
    #[command(trailing_var_arg = true)]
    struct Args {
        /// Source directory to import into an in-memory CAS.
        #[arg(long)]
        source: PathBuf,
        /// Private scratch directory on ext4 or tmpfs.
        #[arg(long)]
        scratch: PathBuf,
        /// New output directory for the result tree and delta.
        #[arg(long)]
        output: PathBuf,
        /// Program and arguments. The program must close all workspace handles before exit.
        #[arg(required = true)]
        command: Vec<OsString>,
    }

    let args = Args::parse();
    let basis = import_dir(&MemoryCas::default().into_dyn(), &args.source)?;
    let target = tempfile::tempdir_in(&args.scratch)?;
    let mut workspace = Workspace::mount(
        basis.clone(),
        Base::Composefs,
        target.path(),
        &args.scratch,
        false,
    )?;
    let status = Command::new(&args.command[0])
        .args(&args.command[1..])
        .current_dir(target.path())
        .status()?;
    if !status.success() {
        return Err(io::Error::other(format!("workspace command ended with {status}")).into());
    }

    let cut = workspace.cut(Base::Composefs, SpecialFiles::Error)?;
    workspace.unmount()?;
    let output = std::path::absolute(&args.output)?;
    let staged = tempfile::tempdir_in(
        output
            .parent()
            .ok_or_else(|| io::Error::other("output requires a parent"))?,
    )?;
    restore(&cut.result, &staged.path().join("tree"))?;
    fs::write(staged.path().join("delta.drisl"), cut.delta.encode())?;
    rustix::fs::renameat_with(
        rustix::fs::CWD,
        staged.path(),
        rustix::fs::CWD,
        output,
        rustix::fs::RenameFlags::NOREPLACE,
    )?;
    let _ = staged.keep();
    println!("{}", cut.result.root());
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("casfs-overlay requires Linux");
    std::process::exit(1);
}
