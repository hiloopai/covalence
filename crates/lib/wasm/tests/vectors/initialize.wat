(module
  (memory (export "memory") 1)
  (func (export "_initialize") i32.const 0 i32.const 42 i32.store8)
  (func (export "alloc") (param i32) (result i32) i32.const 32)
  (func (export "evaluate") (param i32 i32) (result i64)
    i64.const 1))
