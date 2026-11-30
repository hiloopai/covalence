//! Checked-provider acceptance vectors for local and network adapters.
#![deny(missing_docs)]
use covalence_cas_checked::{Authority, Cache, Error, Provider, Scope, View};
use covalence_lib_cid::Blake3;
use std::sync::Arc;

/// An outcome exercised at the checked-provider boundary.
#[derive(Clone, Copy, Debug)]
pub enum Case {
    /// Matching bytes are accepted and cached.
    Good,
    /// Bytes do not match the requested digest.
    Wrong,
    /// A fact names a different block.
    Other,
    /// A fact has the requested digest but a different codec.
    OtherCodec,
    /// Authorization refused the request.
    Denied,
    /// The provider reports the block absent.
    Miss,
    /// The provider failed to read the block.
    Io,
}

/// Inputs and expected checked-provider outcomes.
pub const VECTORS: [(&[u8], Case); 7] = [
    (b"good", Case::Good),
    (b"wrong payload", Case::Wrong),
    (b"different fact", Case::Other),
    (b"different codec", Case::OtherCodec),
    (b"denied", Case::Denied),
    (b"missing", Case::Miss),
    (b"I/O failure", Case::Io),
];

/// Exercise checked answers and cache admissions under two independent scopes.
pub fn exercise(
    topology: &str,
    provider: Arc<dyn Provider>,
    direct_reads: bool,
    scope_for: impl Fn(&str) -> (Scope, Arc<dyn Authority>),
    calls: impl Fn() -> usize,
    last_principal: impl Fn() -> String,
) {
    let cache = Arc::new(Cache::new(provider.clone(), 16, 1024));
    for (principal_index, principal) in ["first", "second"].into_iter().enumerate() {
        let (scope, authority) = scope_for(principal);
        let direct = View::new(scope.clone(), authority.clone(), provider.clone());
        let cached = View::new(scope, authority, cache.clone());
        for (payload, case) in VECTORS {
            let key = Blake3::of(payload).into();
            for view in [&direct, &cached] {
                if !direct_reads && std::ptr::eq(view, &direct) {
                    continue;
                }
                let result = view.get(key, 1024);
                match case {
                    Case::Good => {
                        let fact = result.unwrap().unwrap();
                        assert_eq!(fact.claim(), &key);
                        assert_eq!(fact.bytes().as_ref(), payload);
                    }
                    Case::Wrong | Case::Other | Case::OtherCodec => assert!(
                        matches!(result, Err(Error::Corrupt)),
                        "{topology} {case:?} {result:?}"
                    ),
                    Case::Denied => assert!(matches!(result, Err(Error::Denied))),
                    Case::Miss => assert!(matches!(result, Ok(None))),
                    Case::Io => assert!(matches!(result, Err(Error::Io { .. }))),
                }
            }
            println!(
                "{topology} {principal} {case:?} cache={}",
                cache.entries().unwrap()
            );
            assert_eq!(
                cache.entries().unwrap(),
                principal_index + 1,
                "{topology} {case:?}"
            );
            assert_eq!(last_principal(), principal);
        }
        let before = calls();
        assert!(
            cached
                .get(Blake3::of(b"good").into(), 1024)
                .unwrap()
                .is_some()
        );
        assert_eq!(calls(), before, "warm hit contacted remote");
    }
}
