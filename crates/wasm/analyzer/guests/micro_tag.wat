(module
  (import "covalence_cas" "input_read" (func (param i32 i32 i32) (result i32)))
  (import "covalence_cas" "emit_output" (func (param i32 i32) (result i32)))
  (memory (export "memory") 1)
  ;; An empty input leaves the fresh first byte at zero.
  (func (export "run")
    i32.const 0 i32.const 0 i32.const 1 call 0 drop
    i32.const 0 i32.const 1 call 1 drop))
