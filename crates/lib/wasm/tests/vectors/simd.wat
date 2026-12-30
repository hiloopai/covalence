(module
  (memory (export "memory") 1)
  (func (export "alloc") (param i32) (result i32) i32.const 32)
  (func (export "evaluate") (param i32 i32) (result i64)
    v128.const i32x4 0 0 0 0 drop i64.const 0))
