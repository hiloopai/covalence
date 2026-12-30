(module
  (import "wasi_snapshot_preview1" "random_get" (func))
  (memory (export "memory") 1)
  (func (export "alloc") (param i32) (result i32) i32.const 32)
  (func (export "evaluate") (param i32 i32) (result i64)
    i64.const 0))
