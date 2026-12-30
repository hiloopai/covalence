(module
  (import "env" "mem" (memory 1))
  (export "memory" (memory 0))
  (func (export "alloc") (param i32) (result i32) i32.const 32)
  (func (export "evaluate") (param i32 i32) (result i64)
    i64.const 0))
