// Small integer kernels compiled by rustc to wasm32 for the binaryen-lean corpus
// (tools/binaryen-lean/corpus/rust/build.sh). Every function is scalar-only, so the
// compiled code needs no linear memory once the shadow-stack global and the
// exported memory are stripped.
#![no_std]

#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! {
    loop {}
}

#[no_mangle]
pub extern "C" fn isqrt(n: u32) -> u32 {
    if n < 2 {
        return n;
    }
    let mut x = n;
    let mut y = x / 2 + (x & 1); // (x + 1) / 2 without overflow
    while y < x {
        x = y;
        // x > 0 here; telling the compiler keeps the divide-by-zero panic (and the
        // memory it needs) out of the module.
        unsafe { core::hint::assert_unchecked(x != 0) };
        y = (x + n / x) / 2;
    }
    x
}

#[cfg(not(i32_only))] // i32/i64 conversions: outside the profile
#[no_mangle]
pub extern "C" fn powmod(b: u32, mut e: u32, m: u32) -> u32 {
    if m == 0 {
        return 0;
    }
    unsafe { core::hint::assert_unchecked(m != 0) };
    let m = m as u64;
    let mut b = b as u64 % m;
    let mut r: u64 = 1 % m;
    while e > 0 {
        if e & 1 == 1 {
            r = r * b % m;
        }
        b = b * b % m;
        e >>= 1;
    }
    r as u32
}

#[no_mangle]
pub extern "C" fn bitrev(mut x: u32) -> u32 {
    let mut r = 0u32;
    let mut i = 0;
    while i < 32 {
        r = (r << 1) | (x & 1);
        x >>= 1;
        i += 1;
    }
    r
}

#[cfg(not(i32_only))] // i32/i64 conversions: outside the profile
#[no_mangle]
pub extern "C" fn digits(mut n: u64) -> u32 {
    let mut c = 1;
    while n >= 10 {
        n /= 10;
        c += 1;
    }
    c
}

#[no_mangle]
pub extern "C" fn tri(n: i32) -> i32 {
    let mut s: i32 = 0;
    let mut i = 0;
    while i <= n {
        s = s.wrapping_add(i);
        i += 1;
    }
    s
}

#[no_mangle]
pub extern "C" fn hash(mut x: u32) -> u32 {
    x ^= x >> 16;
    x = x.wrapping_mul(0x7feb_352d);
    x ^= x >> 15;
    x = x.wrapping_mul(0x846c_a68b);
    x ^ (x >> 16)
}
