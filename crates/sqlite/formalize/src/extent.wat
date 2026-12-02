(module
  (import "covalence_cas" "input_read" (func $input (param i32 i32 i32) (result i32)))
  (import "covalence_cas" "blob_open" (func $open (param i32 i32) (result i32)))
  (import "covalence_cas" "blob_len" (func $len (param i32) (result i32)))
  (import "covalence_cas" "blob_read" (func $read (param i32 i32 i32 i32) (result i32)))
  (import "covalence_cas" "emit_output" (func $emit (param i32 i32) (result i32)))
  (memory (export "memory") 1)
  ;; Header: size, file offset, file length, section end, address, alignment,
  ;; then the length and binary CID of the text block.
  (func (export "run") (local $blob i32) (local $size i64)
    (block $done
      i32.const 0 i32.const 0 i32.const 52 call $input
      i32.const 52 i32.ne br_if $done
      i32.const 48 i32.load
      i32.const 128 i32.gt_u br_if $done
      i32.const 52 i32.const 52 i32.const 48 i32.load call $input
      i32.const 48 i32.load i32.ne br_if $done
      i32.const 0 i64.load i64.const 33554432 i64.gt_u br_if $done
      i32.const 52 i32.const 48 i32.load call $open local.tee $blob
      i32.const 0 i32.le_s br_if $done
      i32.const 0 i64.load local.tee $size
      i64.eqz br_if $done
      local.get $blob call $len i64.extend_i32_u local.get $size
      i64.ne br_if $done
      i32.const 8 i64.load i32.const 16 i64.load i64.gt_u br_if $done
      i32.const 16 i64.load i32.const 8 i64.load i64.sub
      local.get $size i64.lt_u br_if $done
      i32.const 8 i64.load i32.const 24 i64.load i64.gt_u br_if $done
      i32.const 24 i64.load i32.const 8 i64.load i64.sub
      local.get $size i64.lt_u br_if $done
      i32.const 32 i64.load i32.const 40 i64.load i64.rem_u
      i64.eqz i32.eqz br_if $done
      local.get $size i32.const 40 i64.load i64.rem_u
      i64.eqz i32.eqz br_if $done
      local.get $blob i32.const 0 i32.const 201 i32.const 1 call $read
      i32.const 1 i32.ne br_if $done
      local.get $blob local.get $size i32.wrap_i64 i32.const 1 i32.sub
      i32.const 201 i32.const 1 call $read
      i32.const 1 i32.ne br_if $done
      i32.const 200 i32.const 1 i32.store8)
    i32.const 200 i32.const 1 call $emit drop))
