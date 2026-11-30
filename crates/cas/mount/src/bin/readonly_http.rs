//! Demonstrate a checked immutable mount from a public, loopback-only HTTP fixture.
//!
//! The issuer supplies a private grant directory under trusted ancestors. An
//! empty regular file named by the exact CID grants a read for this mount;
//! removing it revokes subsequent reads, even when the fact is cached.

#[cfg(target_os = "linux")]
mod linux {
    use std::{
        fs::File,
        io,
        net::SocketAddr,
        os::{
            fd::AsFd,
            unix::fs::{MetadataExt, OpenOptionsExt},
        },
        path::Path,
        sync::Arc,
        time::{Duration, Instant},
    };

    use covalence_cas_checked::{
        Cache, Error, Evidence, Operation, Provider, Query, Scope, Unchecked, View,
    };
    use covalence_cas_mount::{
        readonly::ReadOnly,
        service::{serve, stop_fd},
    };
    use covalence_lib_cid::Cid32;
    use rustix::fs::{AtFlags, FileType, statat};

    const MAX_BLOCK: usize = 2 << 20;

    struct Http {
        agent: ureq::Agent,
        origin: SocketAddr,
    }

    impl Provider for Http {
        fn read(&self, query: &Query<'_>) -> Result<Option<Evidence>, Error> {
            let mut reply = self
                .agent
                .get(format!("http://{}/blocks/{}", self.origin, query.key()))
                .header("Accept-Encoding", "identity")
                .call()
                .map_err(io::Error::other)?;
            match reply.status().as_u16() {
                200 => (),
                401 | 403 => return Err(Error::Denied),
                404 => return Ok(None),
                _ => return Err(Error::Incomplete),
            }
            if reply
                .headers()
                .get_all("Content-Encoding")
                .iter()
                .any(|v| v.as_bytes() != b"identity")
            {
                return Err(Error::Corrupt);
            }
            let bytes = reply
                .body_mut()
                .with_config()
                .limit(query.max_bytes().min(MAX_BLOCK) as u64)
                .read_to_vec()
                .map_err(io::Error::other)?;
            Ok(Some(Evidence::Unchecked(Unchecked(bytes.into()))))
        }
    }

    pub(super) fn run() -> Result<(), Box<dyn std::error::Error>> {
        let args: Vec<_> = std::env::args_os().skip(1).collect();
        let [mount, socket, uid, gid, origin, root, grants] = args.as_slice() else {
            return Err(
            "usage: casfs-readonly-http MOUNT SOCKET UID GID LOOPBACK_IP:PORT ROOT_CID GRANTS_DIR".into(),
        );
        };
        let origin: SocketAddr = origin.to_str().ok_or("invalid origin")?.parse()?;
        if !origin.ip().is_loopback() || origin.port() == 0 {
            return Err("origin must be a numeric loopback address with a nonzero port".into());
        }
        let uid: u32 = uid.to_str().ok_or("invalid uid")?.parse()?;
        let gid = gid.to_str().ok_or("invalid gid")?.parse()?;
        let root: Cid32 = root.to_str().ok_or("invalid root CID")?.parse()?;
        let dir = File::options()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(grants)?;
        let meta = dir.metadata()?;
        let issuer = rustix::process::geteuid().as_raw();
        if meta.uid() != issuer || meta.mode() & 0o077 != 0 {
            return Err("grant directory must be private and owned by the daemon".into());
        }
        let principal = uid.to_string();
        let namespace = origin.to_string();
        let snapshot = root.to_string();
        let scope = Scope::new(
            principal.clone(),
            namespace.clone(),
            snapshot.clone(),
            1,
            Instant::now() + Duration::from_secs(3600),
        );
        let authority = move |scope: &Scope, op: Operation, key: &Cid32| {
            if op != Operation::Read
                || scope.principal() != principal
                || scope.namespace() != namespace
                || scope.snapshot() != snapshot
                || scope.policy_version() != 1
            {
                return Err(Error::Denied);
            }
            let grant = statat(&dir, key.to_string(), AtFlags::SYMLINK_NOFOLLOW)
                .map_err(|_| Error::Denied)?;
            if FileType::from_raw_mode(grant.st_mode) == FileType::RegularFile
                && grant.st_size == 0
                && grant.st_uid == issuer
            {
                Ok(())
            } else {
                Err(Error::Denied)
            }
        };
        let stop = stop_fd()?;
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .proxy(None)
            .max_redirects(0)
            .http_status_as_error(false)
            .timeout_global(Some(Duration::from_secs(5)))
            .max_response_header_size(16 * 1024)
            .build()
            .into();
        let cache = Cache::new(Arc::new(Http { agent, origin }), 256, 4 << 20);
        let view = View::new(scope, Arc::new(authority), Arc::new(cache));
        let backend = ReadOnly::new(root, view, MAX_BLOCK)?;
        serve(
            Arc::new(backend),
            Path::new(mount),
            Path::new(socket),
            uid,
            gid,
            1,
            stop.as_fd(),
        )?;
        Ok(())
    }
}

#[cfg(target_os = "linux")]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    linux::run()
}

#[cfg(not(target_os = "linux"))]
fn main() -> std::process::ExitCode {
    eprintln!("casfs-readonly-http requires Linux");
    std::process::ExitCode::FAILURE
}
