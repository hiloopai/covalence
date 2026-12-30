(module
  (memory (export "memory") 1 1)
  (func (export "alloc") (param i32) (result i32) i32.const 0)
  (func (export "evaluate") (param i32 i32) (result i64)
    i32.const 1 memory.grow i32.const -1 i32.eq
    if unreachable end
    i64.const 0))
