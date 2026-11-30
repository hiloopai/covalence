use covalence_cas_memory::MemoryCas;
use covalence_cas_trait::Cas;
use covalence_cas_vfs::{Delta, Entry, InodeMetadata, Path, Profile, Tree, closure};

#[test]
fn mode_only_overlay_replays_into_a_fresh_store() -> Result<(), Box<dyn std::error::Error>> {
    let cases: Vec<(u16, u16, u16, u16, bool)> = serde_json::from_str(include_str!(
        "../../../../prototypes/cas-provider-laws/vectors/worker-modes.json"
    ))?;
    for (request, mask, created, chmod, changed) in cases {
        let p = Profile::WORKER;
        let source = MemoryCas::default().into_dyn();
        let target = MemoryCas::default().into_dyn();
        let path = Path::parse("dir/leaf")?;
        let base = Tree::empty(source.clone(), p)?.write(&path, b"unchanged", false)?;
        let put = |tree: &Tree, mode| {
            let entry = Entry::File {
                content: tree.content(&path)?,
                executable: mode & 0o100 != 0,
            };
            tree.edit_with_metadata([(
                path.clone(),
                Some((
                    entry,
                    InodeMetadata {
                        mode: Some(mode),
                        ..Default::default()
                    },
                )),
            )])
        };
        let before = put(&base, request & !mask)?;
        let after = put(&before, chmod)?;
        assert_eq!(
            before.lookup_with_metadata(&path)?.unwrap().1.mode,
            Some(created)
        );
        let (cid, delta) = before.diff(&after)?;
        assert_eq!(!delta.is_empty(), changed);
        closure::copy(&*source, &*target, [before.root()])?;
        closure::delta_transfer(&*source, &*target, cid)?;
        let restored =
            Tree::open(target.clone(), p, before.root()).apply(&Delta::load(&*target, cid)?)?;
        restored.verify()?;
        assert_eq!(restored.root(), after.root());
        assert_eq!(
            restored.lookup_with_metadata(&path)?.unwrap().1.mode,
            Some(chmod)
        );
        assert!(
            Tree::open(target.clone(), Profile::TIMESTAMPS, restored.root())
                .verify()
                .is_err()
        );
        assert!(put(&after, 0o4600).is_err());
    }
    Ok(())
}
