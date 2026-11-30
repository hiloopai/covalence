//! A progress counter that never interrupts SQLite.

use std::ffi::{c_int, c_void};
use std::num::NonZeroU32;
use std::ptr;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use crate::{Connection, Result, ffi, misuse};

impl Connection {
    /// Starts counting SQLite progress callbacks at the given instruction interval.
    ///
    /// The returned counter is cumulative across registrations on this
    /// connection. Subtract its value before a query from its value afterward
    /// to count intervals during that query. Concurrent work on the same
    /// connection contributes to the same counter.
    pub fn count_progress(&self, interval: NonZeroU32) -> Result<Arc<AtomicUsize>> {
        let interval = c_int::try_from(interval.get())
            .map_err(|_| misuse("progress interval exceeds c_int::MAX"))?;
        let count = self.1.get_or_init(|| Arc::new(AtomicUsize::new(0)));
        // SAFETY: the counter remains allocated until the handler is
        // unregistered in Connection::drop. FULLMUTEX serializes registration
        // with callbacks, including callbacks from separately owned statements.
        unsafe {
            ffi::sqlite3_progress_handler(
                self.0.as_ptr(),
                interval,
                Some(increment),
                Arc::as_ptr(count).cast_mut().cast(),
            );
        }
        Ok(Arc::clone(count))
    }

    /// Stops counting progress on this connection.
    pub fn stop_counting_progress(&self) {
        // SAFETY: FULLMUTEX serializes unregistration with active callbacks.
        unsafe { ffi::sqlite3_progress_handler(self.0.as_ptr(), 0, None, ptr::null_mut()) };
    }
}

unsafe extern "C" fn increment(data: *mut c_void) -> c_int {
    // SAFETY: count_progress keeps this pointer alive until unregistration.
    let count = unsafe { &*data.cast::<AtomicUsize>() };
    count.fetch_add(1, Ordering::Relaxed);
    0
}
