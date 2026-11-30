//! Demonstrate a checked immutable mount from a public, loopback-only HTTP fixture.
//!
//! The issuer supplies a private grant directory under trusted ancestors. An
//! empty regular file named by the exact CID grants a read for this mount;
//! removing it revokes subsequent reads, even when the fact is cached.
//!
//! Block requests share one keep-alive connection pool and disable Nagle's
//! algorithm (`TCP_NODELAY`). Setting `CASFS_HTTP_NO_DELAY=0` turns Nagle back
//! on, for latency comparisons only.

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
    /// The most of an error reply's body read so the connection can be reused.
    const MAX_ERROR_BODY: u64 = 64 << 10;
    /// Set to `0` to leave Nagle's algorithm on, for A/B latency measurements.
    const NO_DELAY_ENV: &str = "CASFS_HTTP_NO_DELAY";

    /// Whether to set `TCP_NODELAY`: yes unless `CASFS_HTTP_NO_DELAY=0`.
    fn no_delay() -> Result<bool, Box<dyn std::error::Error>> {
        match std::env::var_os(NO_DELAY_ENV) {
            None => Ok(true),
            Some(value) if value == "1" => Ok(true),
            Some(value) if value == "0" => Ok(false),
            Some(_) => Err(format!("{NO_DELAY_ENV} must be 0 or 1").into()),
        }
    }

    /// One agent for every block request: its pool keeps idle connections
    /// to the origin open for reuse.
    fn agent(no_delay: bool) -> ureq::Agent {
        ureq::Agent::config_builder()
            .proxy(None)
            .max_redirects(0)
            .http_status_as_error(false)
            .timeout_global(Some(Duration::from_secs(5)))
            .max_response_header_size(16 * 1024)
            .no_delay(no_delay)
            .build()
            .into()
    }

    struct Http {
        agent: ureq::Agent,
        origin: SocketAddr,
    }

    impl Http {
        /// The body of `/blocks/<key>`, at most `max_bytes`, or `None` for 404.
        fn get(&self, key: &str, max_bytes: usize) -> Result<Option<Vec<u8>>, Error> {
            let mut reply = self
                .agent
                .get(format!("http://{}/blocks/{key}", self.origin))
                .header("Accept-Encoding", "identity")
                .call()
                .map_err(io::Error::other)?;
            let status = reply.status().as_u16();
            if status != 200 {
                // Read the rest of a short error reply so the connection goes
                // back to the pool instead of being closed.
                let _ = reply
                    .body_mut()
                    .with_config()
                    .limit(MAX_ERROR_BODY)
                    .read_to_vec();
            }
            match status {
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
                .limit(max_bytes.min(MAX_BLOCK) as u64)
                .read_to_vec()
                .map_err(io::Error::other)?;
            Ok(Some(bytes))
        }
    }

    impl Provider for Http {
        fn read(&self, query: &Query<'_>) -> Result<Option<Evidence>, Error> {
            let bytes = self.get(&query.key().to_string(), query.max_bytes())?;
            Ok(bytes.map(|bytes| Evidence::Unchecked(Unchecked(bytes.into()))))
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
        let agent = agent(no_delay()?);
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

    #[cfg(test)]
    mod tests {
        use std::{
            io::{BufRead, BufReader, Write},
            net::{TcpListener, TcpStream},
            sync::{
                Arc, Mutex,
                atomic::{AtomicUsize, Ordering},
            },
            thread,
        };

        use super::*;

        /// Serve HTTP/1.1 keep-alive replies on loopback, counting accepted
        /// connections and recording request heads.
        fn serve(
            listener: TcpListener,
            accepted: Arc<AtomicUsize>,
            heads: Arc<Mutex<Vec<String>>>,
        ) {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { return };
                accepted.fetch_add(1, Ordering::SeqCst);
                let heads = heads.clone();
                thread::spawn(move || answer(stream, &heads));
            }
        }

        fn answer(stream: TcpStream, heads: &Mutex<Vec<String>>) {
            let mut writer = stream.try_clone().unwrap();
            let mut reader = BufReader::new(stream);
            loop {
                let mut head = String::new();
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        return;
                    }
                    if line == "\r\n" {
                        break;
                    }
                    head.push_str(&line);
                }
                let (status, body) = if head.starts_with("GET /blocks/hit ") {
                    ("200 OK", "block bytes")
                } else if head.starts_with("GET /blocks/denied ") {
                    ("403 Forbidden", "denied")
                } else {
                    ("404 Not Found", "no such block")
                };
                heads.lock().unwrap().push(head);
                write!(
                    writer,
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
                writer.flush().unwrap();
            }
        }

        #[test]
        fn requests_reuse_one_connection_with_nagle_off() {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let origin = listener.local_addr().unwrap();
            let accepted = Arc::new(AtomicUsize::new(0));
            let heads = Arc::new(Mutex::new(Vec::new()));
            thread::spawn({
                let (accepted, heads) = (accepted.clone(), heads.clone());
                move || serve(listener, accepted, heads)
            });
            let http = Http {
                agent: agent(true),
                origin,
            };
            assert!(http.agent.config().no_delay());
            for _ in 0..3 {
                assert_eq!(http.get("hit", 1024).unwrap().unwrap(), b"block bytes");
                assert_eq!(http.get("miss", 1024).unwrap(), None);
                assert!(matches!(http.get("denied", 1024), Err(Error::Denied)));
            }
            assert_eq!(accepted.load(Ordering::SeqCst), 1, "keep-alive reuse");
            let heads = heads.lock().unwrap();
            assert_eq!(heads.len(), 9);
            assert!(heads.iter().all(|head| {
                head.to_ascii_lowercase()
                    .contains("accept-encoding: identity")
            }));
        }

        #[test]
        fn nagle_can_be_turned_back_on_for_measurements() {
            assert!(!agent(false).config().no_delay());
            assert!(agent(true).config().no_delay());
        }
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
