/// Run the local mount driver with a shutdown descriptor prepared before spawning threads.
pub fn run_driver(
    args: impl IntoIterator<Item = std::ffi::OsString>,
    stop: std::os::fd::BorrowedFd<'_>,
) -> Result<(), Box<dyn std::error::Error>> {
    use std::{path::Path, sync::Arc};

    use crate::Adapter;
    use covalence_cas_memory::MemoryCas;
    use covalence_cas_mount::service::{serve, serve_pinned_probe};
    use covalence_cas_trait::Cas;
    use covalence_cas_vfs::{Profile, Tree, closure, fixture::Scenario};
    use covalence_cas_workspace::{Store, WorkspaceId};

    let args: Vec<_> = args.into_iter().collect();
    let (args, pinned_abi) = match args.as_slice() {
        [flag, abi, rest @ ..] if flag == "--admitted-probe" => {
            let (major, minor) = abi
                .to_str()
                .and_then(|s| s.split_once('.'))
                .ok_or("expected FUSE ABI major.minor")?;
            let [op, _, _, _, _, _, _] = rest else {
                return Err("admitted probe requires create-empty without extra arguments".into());
            };
            if op != "create-empty" {
                return Err("admitted probe only supports create-empty".into());
            }
            (rest, Some((major.parse::<u32>()?, minor.parse::<u32>()?)))
        }
        rest => (rest, None),
    };
    let parse_id = |s: &std::ffi::OsStr| {
        s.to_str()
            .and_then(|raw| {
                WorkspaceId::from_hex(raw).filter(|id| id.to_hex() == raw && id.0 != [0; 16])
            })
            .ok_or("expected 32 nonzero canonical hex digits")
    };
    if let [op, state, tenant, root, uid, epoch] = args
        && op == "policy"
    {
        let state = Path::new(state);
        crate::broker::trusted(state)?;
        let uid = if uid == "deny" {
            None
        } else {
            Some(uid.to_str().ok_or("invalid UID")?.parse()?)
        };
        crate::replay::Authority::open(state, parse_id(tenant)?, parse_id(root)?)?
            .policy(uid, epoch.to_str().ok_or("invalid epoch")?.parse()?)?;
        return Ok(());
    }
    let [op, state, id, mount, socket, uid, gid, rest @ ..] = args else {
        return Err(
            "usage: casfs-workspace OPERATION STATE WORKSPACE_ID MOUNT SOCKET UID GID [--cache-metadata] [--cache-basis-mib=N] [--kernel-cache-ms=N] [TENANT BROKER_DIRECTORY]".into(),
        );
    };
    // Optional cache flags come first; the broker domain arguments follow.
    let flags = rest
        .iter()
        .take_while(|arg| arg.as_encoded_bytes().starts_with(b"--"))
        .count();
    let (options, extra) = rest.split_at(flags);
    let (mut metadata, mut budget) = (false, None);
    let mut lease = None;
    for opt in options {
        match opt.to_str() {
            Some("--cache-metadata") if !metadata => metadata = true,
            Some(s) if s.starts_with("--kernel-cache-ms=") && lease.is_none() => {
                let ms: u64 = s["--kernel-cache-ms=".len()..].parse()?;
                if !(50..=1000).contains(&ms) {
                    return Err("kernel lease must be 50..=1000 ms".into());
                }
                lease = Some(std::time::Duration::from_millis(ms));
            }
            Some(s) if s.starts_with("--cache-basis-mib=") && budget.is_none() => {
                let mib: usize = s["--cache-basis-mib=".len()..].parse()?;
                if mib > 4096 {
                    return Err("basis cache maximum is 4096 MiB".into());
                }
                budget = Some(mib.checked_mul(1 << 20).ok_or("cache size overflow")?);
            }
            _ => return Err("invalid or repeated mount cache option".into()),
        }
    }
    if !extra.is_empty() && (lease.is_some() || op == "open-basis") {
        return Err("kernel caching is not supported with a broker domain".into());
    }
    if (metadata || budget.is_some_and(|bytes| bytes != 0)) && !extra.is_empty() {
        return Err("mount caches are not supported with a broker domain".into());
    }
    let raw_id = id.to_str().ok_or("invalid workspace ID")?;
    let id = WorkspaceId::from_hex(raw_id)
        .filter(|id| id.to_hex() == raw_id && id.0 != [0; 16])
        .ok_or("workspace ID must be 32 lowercase hex digits and nonzero")?;
    let uid = uid.to_str().ok_or("invalid UID")?.parse::<u32>()?;
    let gid = gid.to_str().ok_or("invalid GID")?.parse::<u32>()?;
    let op = op
        .to_str()
        .filter(|op| {
            matches!(
                *op,
                "create-empty"
                    | "create-empty-timestamps"
                    | "create-empty-worker"
                    | "map-empty"
                    | "create-acceptance"
                    | "open-existing"
                    | "open-basis"
            )
        })
        .ok_or("unknown operation")?;
    if op == "open-basis" && (lease.is_none() || metadata || budget.is_some()) {
        return Err("open-basis requires only --kernel-cache-ms=N".into());
    }
    let state = Path::new(state);
    let config = match extra {
        [] => None,
        [tenant, broker] => {
            use std::os::unix::fs::MetadataExt;
            crate::broker::trusted(state)?;
            if state.metadata()?.mode() & 0o077 != 0 || uid == 0 {
                return Err("private state and ordinary client UID required".into());
            }
            crate::broker::trusted(Path::new(mount))?;
            crate::broker::trusted(Path::new(socket).parent().ok_or("socket parent")?)?;
            let auth = crate::replay::Authority::open(state, parse_id(tenant)?, id)?;
            auth.authorize(uid)?;
            Some((auth, Path::new(broker)))
        }
        _ => return Err("expected optional TENANT BROKER_DIRECTORY".into()),
    };
    if matches!(op, "open-existing" | "open-basis") && !state.join("blocks.sqlite").is_file() {
        return Err("missing existing block store".into());
    }
    let store = Store::open(state, None)?;
    let workspace = match op {
        "open-existing" | "open-basis" => store.open_workspace(id)?,
        "create-empty" | "create-empty-timestamps" | "create-empty-worker" | "map-empty" => {
            let profile = if op == "create-empty-worker" {
                Profile::WORKER
            } else if op == "create-empty-timestamps" {
                Profile::TIMESTAMPS
            } else {
                Profile::CANDIDATE
            };
            let origin = Tree::empty(store.cas().clone(), profile)?.root();
            store.create(id, profile, origin, op != "map-empty")?
        }
        "create-acceptance" => {
            let staging = MemoryCas::default().into_dyn();
            let fixture = Scenario::acceptance().build(staging.clone())?;
            let origin = fixture.tree("origin").root();
            closure::copy(staging.as_ref(), store.cas().as_ref(), [origin])?;
            store.create(id, Profile::CANDIDATE, origin, true)?
        }
        _ => unreachable!(),
    };
    if op == "open-basis" {
        let info = workspace.info()?;
        if info.profile != Profile::CANDIDATE {
            return Err("open-basis requires a source-profile origin".into());
        }
        let basis = covalence_cas_mount::readonly::ReadOnly::local_basis(
            info.origin,
            store.local_blocks().clone(),
        )?;
        workspace.close_clean()?;
        return Ok(serve(
            Arc::new(basis),
            Path::new(mount),
            Path::new(socket),
            uid,
            gid,
            1,
            stop,
        )?);
    }
    let mut backend = Adapter::bind(workspace.clone())?;
    if let Some(lease) = lease {
        backend.cache = covalence_cas_mount::backend::KernelCache::Workspace(lease);
    }
    workspace.configure_local_read_cache(metadata, budget.unwrap_or(0))?;
    let broker = config
        .map(|(auth, path)| -> std::io::Result<_> {
            let broker = crate::broker::Broker::open(path)?;
            crate::broker::recover_socket(Path::new(socket))?;
            backend.domain = Some(crate::broker::Domain {
                store,
                session: crate::ForkSession {
                    auth,
                    uid,
                    gid,
                    broker: Arc::downgrade(&broker),
                },
            });
            Ok(broker)
        })
        .transpose()?;
    let fence = backend.fence();
    let backend = Arc::new(backend);
    let mount = Path::new(mount);
    let socket = Path::new(socket);
    let result = match pinned_abi {
        Some(abi) => serve_pinned_probe(backend, mount, socket, (uid, gid), fence, stop, abi),
        None => serve(backend, mount, socket, uid, gid, fence, stop),
    };
    let children = broker.map_or(Ok(()), |b| b.shutdown());
    result.and(children)?;
    workspace.close_clean()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::os::fd::AsFd;

    fn refusal(op: &str, extra: &[&str]) -> String {
        let (stop, _peer) = std::os::unix::net::UnixStream::pair().unwrap();
        let base = [op, "/nonexistent", "01", "m", "s", "1000", "1000"];
        let args = base.iter().chain(extra).map(Into::into);
        super::run_driver(args, stop.as_fd())
            .unwrap_err()
            .to_string()
    }

    #[test]
    fn caches_are_refused_with_a_broker_domain() {
        for flags in [&["--cache-metadata"][..], &["--cache-basis-mib=1"]] {
            let args = [flags, &["tenant", "broker"]].concat();
            assert!(
                refusal("open-existing", &args).contains("broker domain"),
                "{args:?}"
            );
        }
        // A zero budget enables nothing and reaches the next argument check.
        let other = refusal(
            "open-existing",
            &["--cache-basis-mib=0", "tenant", "broker"],
        );
        assert!(!other.contains("broker domain"), "{other}");
        assert!(refusal("open-existing", &["--cache-basis-mib=4097"]).contains("4096"));
        for op in ["map-empty", "open-existing", "open-basis"] {
            assert!(
                refusal(op, &["--kernel-cache-ms=1000", "tenant", "broker"])
                    .contains("broker domain")
            );
        }
        assert!(refusal("open-basis", &["tenant", "broker"]).contains("broker domain"));
    }

    #[test]
    fn broker_denial_is_independent_of_writer_fence() -> Result<(), Box<dyn std::error::Error>> {
        use crate::{Adapter, broker::Domain, replay::Authority};
        use covalence_cas_mount::{
            backend::{Backend, KernelCache},
            service::ChildMount,
        };
        use covalence_cas_vfs::{Profile, Tree};
        use covalence_cas_workspace::{Store, WorkspaceId};
        use std::{
            io,
            sync::{Arc, Weak},
            time::Duration,
        };

        let tmp = tempfile::tempdir()?;
        let path = tmp.path();
        let store = Store::open(path, None)?;
        let origin = Tree::empty(store.cas().clone(), Profile::CANDIDATE)?.root();
        let id = WorkspaceId(1u128.to_be_bytes());
        let ws = store.create(id, Profile::CANDIDATE, origin, true)?;
        let auth = Authority::open(path, WorkspaceId(2u128.to_be_bytes()), id)?;
        let uid = 1234;
        auth.policy(Some(uid), 1)?;
        let mut adapter = Adapter::bind(ws)?;
        adapter.domain = Some(Domain {
            store,
            session: crate::ForkSession {
                auth: auth.clone(),
                uid,
                gid: uid,
                broker: Weak::new(),
            },
        });
        let mut writer_check = adapter.kernel_fence_probe()?;
        writer_check()?;
        adapter.authorize_handoff()?;
        for cache in [
            KernelCache::Workspace(Duration::from_millis(250)),
            KernelCache::Immutable,
        ] {
            adapter.cache = cache;
            assert_eq!(
                adapter.authorize_handoff().unwrap_err().kind(),
                io::ErrorKind::Unsupported
            );
        }
        adapter.cache = KernelCache::Off;
        auth.policy(None, 2)?;
        writer_check()?;
        assert_eq!(
            adapter.authorize_handoff().unwrap_err().raw_os_error(),
            Some(libc::EACCES)
        );

        // Even a standalone cached backend passed to the child API is refused before mounting.
        adapter.domain = None;
        adapter.cache = KernelCache::Workspace(Duration::from_millis(250));
        let socket = path.join("socket");
        let child = ChildMount::start(
            Arc::new(adapter),
            &path.join("absent"),
            &socket,
            uid,
            uid,
            1,
        );
        assert!(matches!(child, Err(e) if e.kind() == io::ErrorKind::Unsupported));
        assert!(!socket.exists());
        Ok(())
    }
}
