//! Fixed names for the WebAssembly query entry points.
#![allow(
    unsafe_code,
    reason = "the host resolves these five reserved export names"
)]

use covalence_experiments_structure_query_guest as guest;

#[unsafe(no_mangle)]
extern "C" fn input(size: usize) -> *mut u8 {
    guest::input(size)
}

#[unsafe(no_mangle)]
extern "C" fn output() -> *const u8 {
    guest::output()
}

#[unsafe(no_mangle)]
extern "C" fn output_len() -> usize {
    guest::output_len()
}

#[unsafe(no_mangle)]
extern "C" fn valid() -> u32 {
    guest::valid()
}

#[unsafe(no_mangle)]
extern "C" fn query() -> u32 {
    guest::query()
}
