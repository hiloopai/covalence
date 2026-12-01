(module
  (func $sq (param $x i32) (result i32) (i32.mul (local.get $x) (local.get $x)))
  (func $inc (param $x i32) (result i32) (i32.add (local.get $x) (i32.const 1)))
  (func $f (export "f") (param $x i32) (result i32)
    (call $inc (call $sq (local.get $x))))
  (func $g (export "g") (param $x i32) (param $y i32) (result i32)
    (i32.add (call $sq (local.get $x)) (call $sq (local.get $y)))))
