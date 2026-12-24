//! What S3 can do that the other stores cannot: lose a reply, and hold
//! objects that are not refs.
#![cfg(feature = "s3")]

use std::{
    num::NonZeroUsize,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use covalence_cas_refs::{Error, Refs, Root, s3::S3Refs};
use covalence_kv_trait::Kv;
use covalence_lib_cid::{Codec, HashFn};
use support::{Reply, Server};

mod support;

fn root(data: &str) -> Root {
    Root::of(Codec::Raw, HashFn::Blake3, data.as_bytes())
}

/// The client repeats a write whose reply was lost, and S3 refuses the repeat.
/// The caller still learns that its write was applied.
#[test]
fn a_lost_reply_is_not_a_conflict() {
    let lose = Arc::new(AtomicBool::new(false));
    let armed = lose.clone();
    let server = Server::start(move |method| {
        if method == "PUT" && armed.swap(false, Ordering::SeqCst) {
            Reply::Lose
        } else {
            Reply::Send
        }
    });
    let refs = S3Refs::new(server.store());
    lose.store(true, Ordering::SeqCst);
    let first = refs.create("main", root("a")).unwrap();
    assert_eq!(refs.get("main").unwrap(), Some(first));
    lose.store(true, Ordering::SeqCst);
    let second = refs
        .compare_and_swap("main", first.version, root("b"))
        .unwrap();
    assert_eq!(refs.get("main").unwrap(), Some(second));
    assert_eq!(second.version.generation, first.version.generation + 1);
    lose.store(true, Ordering::SeqCst);
    refs.delete("main", second.version).unwrap();
    assert_eq!(refs.get("main").unwrap(), None);
}

#[test]
fn other_objects_are_not_refs() {
    let server = Server::start(|_| Reply::Send);
    let refs = S3Refs::new(server.store());
    refs.create("main", root("a")).unwrap();
    let store = server.store();
    // "other" in hexadecimal, but not a record.
    store.put(b"6f74686572", "text".into()).unwrap();
    assert!(matches!(refs.get("other"), Err(Error::Backend { .. })));
    assert!(matches!(
        refs.create("other", root("a")),
        Err(Error::Backend { .. })
    ));
    store.put(b"readme.txt", "text".into()).unwrap();
    let all = refs.list("", "", NonZeroUsize::MAX);
    assert!(matches!(all, Err(Error::Backend { .. })));
    assert_eq!(refs.list("main", "", NonZeroUsize::MAX).unwrap().len(), 1);
}
