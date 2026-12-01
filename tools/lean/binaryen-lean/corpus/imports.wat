(module
  (import "env" "log" (func $log (param i32)))
  (func $f (export "f") (param $x i32) (result i32)
    (call $log (i32.add (i32.const 1) (i32.const 2)))
    (i32.mul (local.get $x) (i32.const 1))))
