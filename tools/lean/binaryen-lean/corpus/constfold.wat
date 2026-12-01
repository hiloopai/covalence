(module
  (func $k (export "k") (result i32)
    (i32.add (i32.mul (i32.const 6) (i32.const 7)) (i32.sub (i32.const 10) (i32.const 10))))
  (func $k64 (export "k64") (result i64)
    (i64.shl (i64.const 1) (i64.const 40)))
  (func $mix (export "mix") (param $x i32) (result i32)
    (i32.add (local.get $x) (i32.mul (i32.const 2) (i32.const 3))))
  (func $trapfold (export "trapfold") (result i32)
    (i32.div_u (i32.const 1) (i32.const 0))))
