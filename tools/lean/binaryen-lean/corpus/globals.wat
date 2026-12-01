(module
  (global $g (mut i64) (i64.const 0))
  (global $k i32 (i32.const 42))
  (func $bump (export "bump") (param $d i64) (result i64)
    (global.set $g (i64.add (global.get $g) (local.get $d)))
    (global.get $g))
  (func $k (export "k") (result i32) (global.get $k)))
