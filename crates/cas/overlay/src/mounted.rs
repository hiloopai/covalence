use std::fs;
use std::io;
use std::os::fd::OwnedFd;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use composefs::mount::mount_at;
use covalence_cas_checked::View;
use covalence_cas_mount::{readonly::ReadOnly, service::ChildMount};
use covalence_cas_vfs::{InodeMetadata, Profile, Tree};
use rustix::fs::{AtFlags, CWD, statat};
use rustix::io::Errno;
use rustix::mount::{
    FsMountFlags, FsOpenFlags, MountAttrFlags, UnmountFlags, fsconfig_create, fsconfig_set_flag,
    fsconfig_set_string, fsmount, fsopen, unmount,
};
use rustix::process::{getegid, geteuid};
use tempfile::{Builder, TempDir};

use crate::harvest::{harvest_with_root, metadata};
use crate::{Cut, Error, SpecialFiles, image};

/// The read-only filesystem to mount beneath an OverlayFS workspace.
pub enum Base {
    /// Materialize a candidate-profile tree as a Composefs EROFS image.
    Composefs,
    /// Serve candidate, timestamp, 32 KiB timestamp, or worker trees through checked FUSE.
    Fuse {
        /// The check performed on each block request.
        view: View,
        /// The largest block the view may admit.
        max_block_bytes: usize,
    },
}

/// A mounted OverlayFS workspace with a private upper and work directory.
pub struct Workspace {
    target: PathBuf,
    scratch: PathBuf,
    user_xattr: bool,
    epoch: Epoch,
    attached: bool,
}

impl Workspace {
    /// Mount a tree in an empty target directory using private scratch space.
    ///
    /// Keep the target and scratch directories under trusted control. Scratch
    /// must be on ext4 or tmpfs. Enable `user_xattr` for a user namespace.
    pub fn mount(
        basis: Tree,
        base: Base,
        target: &Path,
        scratch: &Path,
        user_xattr: bool,
    ) -> Result<Self, Error> {
        let target = target.canonicalize()?;
        let scratch = scratch.canonicalize()?;
        if scratch.starts_with(&target) || fs::read_dir(&target)?.next().transpose()?.is_some() {
            return Err(Error::InvalidConfig {
                reason: "target must be empty and outside scratch's ancestry",
            });
        }
        let (epoch, mount) = Epoch::prepare(basis, base, &scratch, user_xattr)?;
        mount_at(mount, CWD, &target).map_err(io::Error::from)?;
        Ok(Self {
            target,
            scratch,
            user_xattr,
            epoch,
            attached: true,
        })
    }

    /// The tree beneath the current upper directory.
    pub fn basis(&self) -> &Tree {
        &self.epoch.basis
    }

    /// Cut the current epoch and mount the result beneath a fresh upper directory.
    ///
    /// Stop all clients and close their handles before calling. The next
    /// checked FUSE view, if supplied, needs access to the result's blocks.
    /// The old epoch stays available when preparation fails. If both attachment
    /// and rollback fail, retrying the cut uses the retained old upper directory.
    pub fn cut(&mut self, base: Base, special: SpecialFiles) -> Result<Cut, Error> {
        let was_attached = self.attached;
        if was_attached {
            self.unmount()?;
        }
        let step = (|| -> Result<(Cut, Epoch), Error> {
            let cut = harvest_with_root(
                &self.epoch.basis,
                &self.epoch.upper,
                special,
                self.epoch.initial_root,
                self.user_xattr,
            )?;
            let (next, mount) =
                Epoch::prepare(cut.result.clone(), base, &self.scratch, self.user_xattr)?;
            mount_at(mount, CWD, &self.target).map_err(io::Error::from)?;
            Ok((cut, next))
        })();
        match step {
            Ok((cut, next)) => {
                self.attached = true;
                self.epoch = next;
                Ok(cut)
            }
            Err(error) => {
                if was_attached {
                    self.attached = self.epoch.attach(&self.target, self.user_xattr).is_ok();
                }
                Err(error)
            }
        }
    }

    /// Unmount the workspace, leaving it owned by this handle if it is busy.
    pub fn unmount(&mut self) -> io::Result<()> {
        if self.attached {
            unmount(&self.target, UnmountFlags::empty())?;
            self.attached = false;
        }
        Ok(())
    }
}

impl Drop for Workspace {
    fn drop(&mut self) {
        if self.unmount().is_err() {
            // Clients can still hold live references. Retain both mounts and
            // their backing storage until the owning namespace is torn down.
            self.epoch.retain();
        }
    }
}

struct Epoch {
    basis: Tree,
    lower: PathBuf,
    upper: PathBuf,
    work: PathBuf,
    initial_root: Option<InodeMetadata>,
    mounted: Option<Lower>,
    staging: Option<TempDir>,
}

enum Lower {
    Fuse(ChildMount),
    Composefs(PathBuf),
}

impl Drop for Lower {
    fn drop(&mut self) {
        match self {
            Self::Composefs(path) => {
                let _ = unmount(path.as_path(), UnmountFlags::DETACH);
            }
            Self::Fuse(child) => {
                let _ = child.try_unmount();
            }
        }
    }
}

impl Epoch {
    fn prepare(
        basis: Tree,
        base: Base,
        scratch: &Path,
        user_xattr: bool,
    ) -> Result<(Self, OwnedFd), Error> {
        let profile = basis.profile();
        match (&base, profile) {
            (Base::Composefs, Profile::CANDIDATE)
            | (
                Base::Fuse { .. },
                Profile::CANDIDATE
                | Profile::TIMESTAMPS
                | Profile::TIMESTAMPS_32K
                | Profile::WORKER,
            ) => {}
            (Base::Composefs, profile) if profile.has_timestamps() => {
                return Err(Error::InvalidConfig {
                    reason: "EROFS cannot preserve distinct atime and ctime; use Base::Fuse for timestamp and worker profiles",
                });
            }
            _ => {
                return Err(Error::InvalidConfig {
                    reason: "unsupported OverlayFS base profile",
                });
            }
        }
        let staging = Builder::new().prefix("cas-overlay-").tempdir_in(scratch)?;
        let lower = staging.path().join("lower");
        let upper = staging.path().join("upper");
        let work = staging.path().join("work");
        for path in [&lower, &upper, &work] {
            fs::create_dir(path)?;
        }
        let root = basis.directory_metadata()?;
        fs::set_permissions(
            &upper,
            fs::Permissions::from_mode(root.mode.unwrap_or(0o755).into()),
        )?;
        if basis.profile().has_timestamps() {
            let time = |time: covalence_cas_vfs::Timestamp| {
                time.to_system_time().ok_or(Error::Invalid {
                    reason: "root timestamp is out of range",
                })
            };
            let times = fs::FileTimes::new()
                .set_accessed(time(root.times.atime)?)
                .set_modified(time(root.times.mtime)?);
            fs::File::open(&upper)?.set_times(times)?;
        }
        let mounted = match base {
            Base::Composefs => {
                let image = image::build(&basis, staging.path())?;
                mount_at(image, CWD, &lower).map_err(io::Error::from)?;
                Lower::Composefs(lower.clone())
            }
            Base::Fuse {
                view,
                max_block_bytes,
            } => {
                let backend = ReadOnly::new_with_profile(
                    basis.root().into(),
                    profile,
                    view,
                    max_block_bytes,
                )?;
                let child = ChildMount::start(
                    Arc::new(backend),
                    &lower,
                    &staging.path().join("lower.sock"),
                    geteuid().as_raw(),
                    getegid().as_raw(),
                    0,
                )?;
                Lower::Fuse(child)
            }
        };
        let mut epoch = Self {
            basis,
            lower,
            upper,
            work,
            initial_root: None,
            mounted: Some(mounted),
            staging: Some(staging),
        };
        let mount = epoch.start_overlay(user_xattr)?;
        Ok((epoch, mount))
    }

    fn start_overlay(&mut self, user_xattr: bool) -> Result<OwnedFd, Error> {
        let mount = self.detached_overlay(user_xattr).map_err(io::Error::from)?;
        let profile = self.basis.profile();
        if profile.has_timestamps() {
            // OverlayFS can set its UUID xattr on the upper root at mount
            // creation. Capture the baseline after that ctime change and
            // before attaching the mount where clients can mutate it.
            let root =
                statat(CWD, &self.upper, AtFlags::SYMLINK_NOFOLLOW).map_err(io::Error::from)?;
            self.initial_root = Some(metadata(profile, &root)?);
        }
        Ok(mount)
    }

    fn detached_overlay(&self, user_xattr: bool) -> Result<OwnedFd, Errno> {
        let options = fsopen("overlay", FsOpenFlags::FSOPEN_CLOEXEC)?;
        // The legacy lowerdir option treats colon and backslash as separators.
        if self
            .lower
            .as_os_str()
            .as_encoded_bytes()
            .iter()
            .any(|c| matches!(c, b':' | b'\\'))
        {
            return Err(Errno::INVAL);
        }
        fsconfig_set_string(&options, "lowerdir", &self.lower)?;
        fsconfig_set_string(&options, "upperdir", &self.upper)?;
        fsconfig_set_string(&options, "workdir", &self.work)?;
        fsconfig_set_string(
            &options,
            "redirect_dir",
            if user_xattr { "off" } else { "on" },
        )?;
        fsconfig_set_string(&options, "index", "off")?;
        fsconfig_set_string(&options, "xino", "auto")?;
        // Metadata-only copy-up is understood by the harvester. Keep it off
        // here so the same mount settings work with userxattr and checked FUSE.
        fsconfig_set_string(&options, "metacopy", "off")?;
        if user_xattr {
            fsconfig_set_flag(&options, "userxattr")?;
        }
        fsconfig_create(&options)?;
        fsmount(
            &options,
            FsMountFlags::FSMOUNT_CLOEXEC,
            Self::mount_attr_flags(),
        )
    }

    const fn mount_attr_flags() -> MountAttrFlags {
        MountAttrFlags::MOUNT_ATTR_NOSUID.union(MountAttrFlags::MOUNT_ATTR_NODEV)
    }

    fn attach(&self, target: &Path, user_xattr: bool) -> io::Result<()> {
        let mount = self.detached_overlay(user_xattr)?;
        Ok(mount_at(mount, CWD, target)?)
    }

    fn retain(&mut self) {
        if let Some(staging) = self.staging.take() {
            let _ = staging.keep();
        }
        if let Some(lower) = self.mounted.take() {
            std::mem::forget(lower);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use covalence_cas_memory::MemoryCas;
    use covalence_cas_trait::Cas;
    use covalence_cas_vfs::{Delta, InodeTimes, Timestamp};
    use rustix::mount::{MountFlags, mount};

    #[test]
    fn fsmount_uses_nosuid_and_nodev_flags() {
        let flags = Epoch::mount_attr_flags();
        assert!(flags.contains(MountAttrFlags::MOUNT_ATTR_NOSUID));
        assert!(flags.contains(MountAttrFlags::MOUNT_ATTR_NODEV));
    }

    #[test]
    fn cut_unmounts_before_harvest() {
        let scratch = tempfile::tempdir().unwrap();
        let [lower, upper, work, target] =
            ["lower", "upper", "work", "target"].map(|name| scratch.path().join(name));
        for path in [&lower, &upper, &work, &target] {
            fs::create_dir(path).unwrap();
        }
        // Place a FIFO in `upper` that would cause `harvest_with_root` to return
        // `Err(Error::SpecialFile)`. Because `target` is not an active mountpoint,
        // `unmount(&self.target)` fails with `EINVAL` (an `Error::Io`) BEFORE
        // `harvest_with_root` is ever reached.
        rustix::fs::mkfifoat(CWD, upper.join("fifo"), rustix::fs::Mode::RUSR).unwrap();

        let basis = Tree::empty(MemoryCas::default().into_dyn(), Profile::CANDIDATE).unwrap();
        let mut workspace = Workspace {
            target,
            scratch: scratch.path().to_owned(),
            user_xattr: true,
            epoch: Epoch {
                basis,
                lower,
                upper,
                work,
                initial_root: None,
                mounted: None,
                staging: None,
            },
            attached: true,
        };

        let result = workspace.cut(Base::Composefs, SpecialFiles::Error);
        assert!(
            matches!(result, Err(Error::Io { .. })),
            "expected unmount Io error before harvest SpecialFile error"
        );
        assert!(
            workspace.attached,
            "failed unmount must leave workspace marked attached"
        );

        // When already detached (`attached == false`), `cut()` proceeds to harvest
        // and hits the SpecialFile error on the FIFO.
        workspace.attached = false;
        let result = workspace.cut(Base::Composefs, SpecialFiles::Error);
        assert!(
            matches!(result, Err(Error::SpecialFile { .. })),
            "expected harvest SpecialFile error when already detached"
        );
    }

    #[test]
    #[ignore = "requires a private mount namespace with tmpfs and OverlayFS authority"]
    fn kernel_initialization_is_not_a_root_edit() {
        let scratch = tempfile::tempdir().unwrap();
        mount("tmpfs", scratch.path(), "tmpfs", MountFlags::NOATIME, None).unwrap();
        let _scratch_mount = Lower::Composefs(scratch.path().to_owned());

        let [lower, upper, work, target] =
            ["lower", "upper", "work", "target"].map(|name| scratch.path().join(name));
        for path in [&lower, &upper, &work, &target] {
            fs::create_dir(path).unwrap();
        }
        let basis = Tree::empty(MemoryCas::default().into_dyn(), Profile::WORKER)
            .unwrap()
            .with_directory_metadata(InodeMetadata {
                mode: Some(0o755),
                times: InodeTimes {
                    atime: Timestamp::new(1, 0).unwrap(),
                    mtime: Timestamp::new(2, 0).unwrap(),
                    ctime: Timestamp::new(3, 0).unwrap(),
                },
            })
            .unwrap();
        let mut epoch = Epoch {
            basis,
            lower,
            upper,
            work,
            initial_root: None,
            mounted: None,
            staging: None,
        };
        let overlay = epoch.start_overlay(true).unwrap();
        mount_at(overlay, CWD, target.as_path()).unwrap();
        let _overlay_mount = Lower::Composefs(target.clone());
        let cut = || {
            harvest_with_root(
                &epoch.basis,
                &epoch.upper,
                SpecialFiles::Error,
                epoch.initial_root,
                true,
            )
            .unwrap()
        };
        assert!(Delta::from(cut().delta).is_empty());

        fs::set_permissions(&target, fs::Permissions::from_mode(0o700)).unwrap();
        let changed = cut().result.directory_metadata().unwrap();
        let original = epoch.basis.directory_metadata().unwrap();
        assert_eq!(changed.mode, Some(0o700));
        assert_ne!(changed.times.ctime, original.times.ctime);
        assert_eq!(changed.times.atime, original.times.atime);
        assert_eq!(changed.times.mtime, original.times.mtime);
    }
}
