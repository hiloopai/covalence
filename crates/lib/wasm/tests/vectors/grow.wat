(module
  (memory (export "memory") 1)
  (func (export "alloc") (param i32) (result i32) i32.const 32)
  (func (export "evaluate") (param i32 i32) (result i64)
    i32.const 1 memory.grow drop
    i32.const 65536 i32.const 255 i32.store8
    i64.const 0x1000000000001))
