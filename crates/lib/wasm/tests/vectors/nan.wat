(module
  (memory (export "memory") 1)
  (func (export "alloc") (param i32) (result i32) i32.const 0)
  (func (export "evaluate") (param i32 i32) (result i64)
    i32.const 0
    f32.const nan:0x401234 f32.const 1 f32.add f32.store
    i64.const 4))
