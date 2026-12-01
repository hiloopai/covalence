(module
  (func $f (export "f") (param $x i32) (param $y i64) (result i64)
    (i64.add
      (i64.mul (local.get $y) (i64.const 1))
      (i64.add (local.get $y) (i64.const 0))))
  (func $g (export "g") (param $x i32) (result i32)
    (i32.or (i32.and (local.get $x) (i32.const -1)) (i32.const 0)))
  (func $h (export "h") (param $x i32) (result i32)
    (i32.add (i32.xor (local.get $x) (local.get $x)) (i32.mul (local.get $x) (i32.const 0)))))
