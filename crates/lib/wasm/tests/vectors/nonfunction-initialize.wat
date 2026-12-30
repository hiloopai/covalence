(module
  (memory (export "memory") 1)
  (global (export "_initialize") i32 (i32.const 0))
  (func (export "alloc") (param i32) (result i32) i32.const 32)
  (func (export "evaluate") (param i32 i32) (result i64)
    i64.const 0))
