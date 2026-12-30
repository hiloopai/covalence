(module
  (memory (export "memory") 1)
  (data (i32.const 0) "guest-secret")
  (func (export "alloc") (param i32) (result i32) i32.const 32)
  (func (export "evaluate") (param i32 i32) (result i64)
    unreachable))
