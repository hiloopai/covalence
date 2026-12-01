;; Ill-typed: the body produces an i64 where an i32 is expected.
(module
  (func (export "f") (result i32) (i64.const 1)))
