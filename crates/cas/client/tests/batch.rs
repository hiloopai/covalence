use covalence_cas_client::WriteBatch;
use covalence_cas_memory::MemoryCas;
use covalence_cas_trait::{Cas, Error, Get, Put, PutDrisl, ScopeOptions};
use covalence_lib_cid::Cid;

#[test]
fn staged_blocks_are_private_until_flush() -> Result<(), Error> {
    let upstream = MemoryCas::default().into_dyn();
    let writer = WriteBatch::new(upstream.clone(), 66);
    let reader = WriteBatch::new(upstream, 0);
    let raw = writer.put(vec![1].into())?;
    let typed: Cid = writer.put_bdasl(vec![1].into())?.into();
    let second = writer.put(vec![2].into())?;
    assert_eq!(writer.get(&typed)?.unwrap(), writer.get(&raw)?.unwrap());
    assert_eq!(
        writer.get_retained_fact(&typed, 1)?.unwrap().claim(),
        &typed
    );
    assert!(reader.get(&typed)?.is_none());
    assert!(reader.get(&second)?.is_none());
    let excess = writer.put("".into())?;
    assert!(reader.has(&excess)?);
    assert_eq!(writer.flush()?, 2);
    assert!(writer.get_retained_fact(&typed, 1)?.is_none());
    assert!(reader.has(&typed)?);
    assert!(reader.has(&second)?);
    assert_eq!(writer.flush()?, 0);

    let abandoned = writer.put(vec![3].into())?;
    drop(writer);
    assert!(reader.get(&abandoned)?.is_none());
    Ok(())
}

#[test]
fn failed_flush_preserves_pending_writes() -> Result<(), Error> {
    let origin = MemoryCas::default().into_dyn();
    let scope = origin.clone().scope(ScopeOptions::default())?;
    let writer = WriteBatch::new(scope.clone(), 64);
    let cid = writer.put("pending".into())?;
    scope.close()?;
    assert!(writer.flush().is_err());
    assert!(!origin.has(&cid)?);
    assert_eq!(writer.get(&cid)?.unwrap(), "pending");
    Ok(())
}
