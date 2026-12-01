(module
  (global $unused (mut i32) (i32.const 7))
  (func $dead (param $x i32) (result i32) (i32.mul (local.get $x) (i32.const 100)))
  (func $alsodead (result i32) (call $dead (i32.const 1)))
  (func $live (export "live") (param $x i32) (result i32) (i32.sub (local.get $x) (i32.const 1))))
