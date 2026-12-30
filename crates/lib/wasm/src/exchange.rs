use wasmtime51::{Instance, Store, Trap};

use crate::{Error, Limits};

pub(crate) fn classify(error: wasmtime51::Error) -> Error {
    if let Some(reason) = error.downcast_ref::<Error>() {
        return *reason;
    }
    match error.downcast_ref::<Trap>() {
        Some(Trap::OutOfFuel) => Error::OutOfFuel,
        Some(Trap::MemoryOutOfBounds | Trap::TableOutOfBounds) => Error::OutOfBounds,
        Some(_) => Error::Trap,
        None => Error::Host,
    }
}

fn range(ptr: u32, len: u32) -> Result<std::ops::Range<usize>, Error> {
    let end = ptr.checked_add(len).ok_or(Error::OutOfBounds)?;
    Ok(ptr as usize..end as usize)
}

pub(crate) fn exchange<T: 'static>(
    store: &mut Store<T>,
    instance: Instance,
    input: &[u8],
    limits: Limits,
) -> Result<Vec<u8>, Error> {
    let memory = instance
        .get_memory(&mut *store, "memory")
        .ok_or(Error::InvalidAbi)?;
    if instance.get_export(&mut *store, "_initialize").is_some() {
        instance
            .get_typed_func::<(), ()>(&mut *store, "_initialize")
            .map_err(|_| Error::InvalidAbi)?
            .call(&mut *store, ())
            .map_err(classify)?;
    }
    let len = u32::try_from(input.len()).map_err(|_| Error::OutOfBounds)?;
    let ptr = instance
        .get_typed_func::<u32, u32>(&mut *store, "alloc")
        .map_err(|_| Error::InvalidAbi)?
        .call(&mut *store, len)
        .map_err(classify)?;
    memory
        .data_mut(&mut *store)
        .get_mut(range(ptr, len)?)
        .ok_or(Error::OutOfBounds)?
        .copy_from_slice(input);

    let packed = instance
        .get_typed_func::<(u32, u32), u64>(&mut *store, "evaluate")
        .map_err(|_| Error::InvalidAbi)?
        .call(&mut *store, (ptr, len))
        .map_err(classify)?;
    let len = packed as u32;
    if len > limits.output_bytes {
        return Err(Error::OutputLimit);
    }
    // Reacquire memory after the guest has had a chance to grow it.
    let answer = memory
        .data(store)
        .get(range((packed >> 32) as u32, len)?)
        .ok_or(Error::OutOfBounds)?;
    let mut output = Vec::new();
    output
        .try_reserve_exact(answer.len())
        .map_err(|_| Error::Host)?;
    output.extend_from_slice(answer);
    Ok(output)
}
