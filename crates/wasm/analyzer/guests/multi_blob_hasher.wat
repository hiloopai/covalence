(module
  (import "covalence_cas" "input_len" (func $input_len (result i32)))
  (import "covalence_cas" "input_read" (func $input_read (param i32 i32 i32) (result i32)))
  (import "covalence_cas" "blob_open" (func $open (param i32 i32) (result i32)))
  (import "covalence_cas" "blob_len" (func $len (param i32) (result i32)))
  (import "covalence_cas" "blob_read" (func $read (param i32 i32 i32 i32) (result i32)))
  (import "covalence_cas" "emit_output" (func $emit (param i32 i32) (result i32)))
  (memory (export "memory") 1)
  (func (export "run") (local $n i32) (local $handle i32) (local $i i32)
    (local $length i32) (local $hash i32)
    call $input_len local.tee $n i32.const 128 i32.gt_u if unreachable end
    i32.const 0 i32.const 0 local.get $n call $input_read drop
    i32.const 0 local.get $n call $open local.tee $handle
    i32.const 1 i32.lt_s if unreachable end
    local.get $handle call $len local.set $length
    i32.const 0x811c9dc5 local.set $hash
    block $done
      loop $next
        local.get $i local.get $length i32.ge_u br_if $done
        local.get $handle local.get $i i32.const 128 i32.const 1 call $read
        i32.const 1 i32.ne if unreachable end
        local.get $hash i32.const 128 i32.load8_u i32.xor
        i32.const 0x01000193 i32.mul local.set $hash
        local.get $i i32.const 1 i32.add local.set $i
        br $next
      end
    end
    i32.const 0 local.get $hash i32.store
    i32.const 0 i32.const 4 call $emit drop))
