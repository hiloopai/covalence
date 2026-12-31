#![cfg(all(feature = "native", not(target_arch = "wasm32")))]

use covalence_lib_cid::{Blake3, Fact};
use covalence_lib_wasm::{Budget, Error, Limits, Profile, WasmRuntime};

#[test]
fn rejects_invalid_slot_counts() {
    for slots in [0, 1025, usize::MAX] {
        assert!(matches!(
            WasmRuntime::new_pooled(Profile::default(), 0, slots),
            Err(Error::Unsupported)
        ));
    }
}

#[test]
fn one_slot_resets_globals_and_memory_after_success_and_traps() {
    let runtime = WasmRuntime::new_pooled(Profile::default(), 0, 1).unwrap();
    // Check both retained pages and a page grown beyond the resident prefix.
    // Return a distinct answer on stale state so an expected trap cannot hide it.
    let guests = [17u8, 93].map(|marker| {
        let wasm = wat::parse_str(format!(
            r#"(module
                (memory (export "memory") 2)
                (global $g (mut i32) (i32.const {marker}))
                (func (export "alloc") (param i32) (result i32) i32.const 32)
                (func (export "evaluate") (param i32 i32) (result i64)
                    global.get $g i32.const {marker} i32.ne
                    i32.const 1 memory.grow i32.const 2 i32.ne i32.or
                    i32.const 0 i32.load8_u i32.or
                    i32.const 131071 i32.load8_u i32.or
                    i32.const 131072 i32.load8_u i32.or
                    if i64.const 0 return end
                    i32.const 255 global.set $g
                    i32.const 0 i32.const {marker} i32.store8
                    i32.const 131071 i32.const {marker} i32.store8
                    i32.const 131072 i32.const {marker} i32.store8
                    local.get 1 if unreachable end
                    i64.const 1))"#
        ))
        .unwrap();
        (marker, runtime.compile_bytes(wasm.into()).unwrap())
    });

    let budget = Budget::default();
    for cycle in 0..1000 {
        for (marker, guest) in &guests {
            if cycle % 2 == 0 {
                assert_eq!(guest.run(b"trap", &budget), Err(Error::Trap));
            } else {
                assert_eq!(guest.run(b"", &budget).unwrap(), [*marker]);
            }
        }
    }
}

#[test]
fn large_module_fits_profile_when_compiled_or_loaded_into_pool() {
    // 65,536 globals alone need 1 MiB of VMContext, the default pool ceiling.
    let globals = "(global (mut i32) (i32.const 0))".repeat(65536);
    let wasm = wat::parse_str(format!(
        r#"(module
            (memory (export "memory") 2048)
            (table 80000 funcref)
            {globals}
            (func (export "alloc") (param i32) (result i32) i32.const 0)
            (func (export "evaluate") (param i32 i32) (result i64)
                i32.const 42 global.set 65535
                i32.const 0x7ffffff global.get 65535 i32.store8
                i64.const 0x07ffffff00000001))"#
    ))
    .unwrap();
    let profile = Profile {
        limits: Limits {
            memory_bytes: 128 << 20,
            table_elements: 80000,
            ..Limits::default()
        },
    };
    let source = Fact::<Blake3>::of(wasm.into()).widen();
    let compiler = WasmRuntime::new(profile, 0).unwrap();
    let artifact = compiler.precompile(&source).unwrap();
    let pool = WasmRuntime::new_pooled(profile, 0, 1).unwrap();
    for module in [pool.load(&source, &artifact), pool.compile(&source)] {
        assert_eq!(module.unwrap().run(b"", &Budget::default()).unwrap(), [42]);
    }
}
