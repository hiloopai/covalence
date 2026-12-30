(module
  (memory (export "memory") 1)
  (global (mut i32) (i32.const 0))
  (func (export "alloc") (param i32) (result i32) i32.const 32)
  (func (export "evaluate") (param i32 i32) (result i64)
    global.get 0 if unreachable end
    i32.const 1 global.set 0
    i32.const 0 i32.load8_u if unreachable end
    i32.const 0 i32.const 42 i32.store8
    local.get 1 if unreachable end
    i64.const 1))
